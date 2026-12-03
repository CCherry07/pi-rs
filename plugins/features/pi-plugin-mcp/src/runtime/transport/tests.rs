use serde_json::value::RawValue;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::response::Response;
use futures::StreamExt;
use tokio_util::sync::CancellationToken;

use super::encode_outbound;
use super::http::{HttpAuth, HttpTransport};
use super::stdio::StdioTransport;
use super::stdio::{StdioDiagnostic, StdioLineDecoder, StdioLineEvent, frame_outbound};
use crate::diagnostics::StderrCapture;
use crate::peer::{InboundAdmission, McpHandlerError, McpOutbound, McpPeerError};
use crate::peer::{McpNotification, McpPeerHandler, McpServerRequest};
use crate::protocol::{McpIncoming, McpProtocolCodec, McpRequestId};
use crate::service::McpService;

use super::test_support as support;

fn document(raw: &str) -> Arc<RawValue> {
    pi_core::json::parse_raw_value(raw.as_bytes()).unwrap()
}

fn legacy_initialize_result() -> Arc<RawValue> {
    document(
        r#"{"protocolVersion":"2025-11-25","capabilities":{},"serverInfo":{"name":"fixture","version":"1"}}"#,
    )
}

fn request_head(body: &Bytes) -> Option<(McpRequestId, String)> {
    match McpProtocolCodec::standard().decode(body.to_vec()).unwrap() {
        McpIncoming::Request { id, method, .. } => Some((id, method)),
        McpIncoming::Notification { .. } => None,
        message => panic!("unexpected client message: {message:?}"),
    }
}

fn json_response(id: McpRequestId, result: Arc<RawValue>, session: &str) -> Response {
    let body = encode_outbound(&McpOutbound::Response {
        id,
        result,
        origin: None,
    })
    .unwrap();
    Response::builder()
        .header(header::CONTENT_TYPE, "application/json")
        .header("mcp-session-id", session)
        .body(Body::from(body.as_ref().to_vec()))
        .unwrap()
}

struct GateAuth {
    entered: tokio::sync::Semaphore,
    release: tokio::sync::Semaphore,
}

struct GateRefreshAuth {
    entered: tokio::sync::Semaphore,
    release: tokio::sync::Semaphore,
}

struct RefreshAuth {
    token: std::sync::Mutex<&'static str>,
    refreshes: std::sync::atomic::AtomicUsize,
}

struct GateCallAuth {
    calls: std::sync::atomic::AtomicUsize,
    gate_call: usize,
    entered: tokio::sync::Semaphore,
    release: tokio::sync::Semaphore,
}

#[async_trait]
impl HttpAuth for RefreshAuth {
    async fn token(&self) -> Result<Option<String>, McpPeerError> {
        Ok(Some(self.token.lock().unwrap().to_string()))
    }

    async fn refresh(&self) -> Result<bool, McpPeerError> {
        *self.token.lock().unwrap() = "fresh";
        self.refreshes
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(true)
    }
}

#[async_trait]
impl HttpAuth for GateAuth {
    async fn token(&self) -> Result<Option<String>, McpPeerError> {
        self.entered.add_permits(1);
        self.release.acquire().await.unwrap().forget();
        Ok(Some("token".to_owned()))
    }
}

#[async_trait]
impl HttpAuth for GateRefreshAuth {
    async fn token(&self) -> Result<Option<String>, McpPeerError> {
        Ok(Some("stale".to_owned()))
    }

    async fn refresh(&self) -> Result<bool, McpPeerError> {
        self.entered.add_permits(1);
        self.release.acquire().await.unwrap().forget();
        Ok(true)
    }
}

#[async_trait]
impl HttpAuth for GateCallAuth {
    async fn token(&self) -> Result<Option<String>, McpPeerError> {
        let call = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        if call == self.gate_call {
            self.entered.add_permits(1);
            self.release.acquire().await.unwrap().forget();
        }
        Ok(Some(
            if call >= self.gate_call {
                "fresh"
            } else {
                "old"
            }
            .to_owned(),
        ))
    }
}

#[tokio::test]
async fn cancelled_request_waiting_for_auth_never_dispatches() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let application_posts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let cancellation_posts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let uri = format!("http://{}/mcp", listener.local_addr().unwrap());
    let router = axum::Router::new().route(
        "/mcp",
        axum::routing::post({
            let application_posts = application_posts.clone();
            let cancellation_posts = cancellation_posts.clone();
            move |body: Bytes| {
                match McpProtocolCodec::standard().decode(body.to_vec()).unwrap() {
                    McpIncoming::Request { method, .. } if method == "ping" => {
                        application_posts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    }
                    McpIncoming::Notification { method, .. }
                        if method == "notifications/cancelled" =>
                    {
                        cancellation_posts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    }
                    message => panic!("unexpected cancelled-request POST: {message:?}"),
                }
                async { axum::http::StatusCode::ACCEPTED }
            }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let auth = std::sync::Arc::new(GateAuth {
        entered: tokio::sync::Semaphore::new(0),
        release: tokio::sync::Semaphore::new(0),
    });
    let transport = HttpTransport::new(uri.into()).with_auth(auth.clone());
    let service = McpService::start(
        std::sync::Arc::new(TestHandler),
        4,
        4,
        4,
        move |channels, inbound, cancellation| transport.run(channels, inbound, cancellation),
    );
    let request = service.peer().request("ping", None).await.unwrap();
    auth.entered.acquire().await.unwrap().forget();
    drop(request);
    auth.release.add_permits(1);
    tokio::time::sleep(Duration::from_millis(50)).await;

    assert_eq!(
        application_posts.load(std::sync::atomic::Ordering::SeqCst),
        0
    );
    assert_eq!(
        cancellation_posts.load(std::sync::atomic::Ordering::SeqCst),
        1
    );
    service.close(Duration::from_secs(1)).await.unwrap();
    server.abort();
}

#[tokio::test]
async fn cancelled_auth_wait_releases_the_data_admission_slot() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let auth = std::sync::Arc::new(GateAuth {
        entered: tokio::sync::Semaphore::new(0),
        release: tokio::sync::Semaphore::new(0),
    });
    let transport = HttpTransport::new("http://127.0.0.1:9/mcp".into())
        .with_auth(auth.clone())
        .with_max_concurrent_requests(1);
    let service = McpService::start(
        std::sync::Arc::new(TestHandler),
        4,
        4,
        4,
        move |channels, inbound, cancellation| transport.run(channels, inbound, cancellation),
    );

    let first = service.peer().request("first", None).await.unwrap();
    auth.entered.acquire().await.unwrap().forget();
    drop(first);

    let second = service.peer().request("second", None).await.unwrap();
    tokio::time::timeout(Duration::from_millis(100), auth.entered.acquire_many(2))
        .await
        .expect("cancellation control and the second data request must both acquire auth")
        .unwrap()
        .forget();
    drop(second);

    service.close(Duration::from_secs(1)).await.unwrap();
}

#[tokio::test]
async fn cancelled_refresh_wait_releases_the_data_admission_slot() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let uri = format!("http://{}/mcp", listener.local_addr().unwrap());
    let router = axum::Router::new().route(
        "/mcp",
        axum::routing::post(|| async { StatusCode::UNAUTHORIZED }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let auth = std::sync::Arc::new(GateRefreshAuth {
        entered: tokio::sync::Semaphore::new(0),
        release: tokio::sync::Semaphore::new(0),
    });
    let transport = HttpTransport::new(uri.into())
        .with_auth(auth.clone())
        .with_max_concurrent_requests(1);
    let service = McpService::start(
        std::sync::Arc::new(TestHandler),
        4,
        4,
        4,
        move |channels, inbound, cancellation| transport.run(channels, inbound, cancellation),
    );

    let first = service.peer().request("first", None).await.unwrap();
    auth.entered.acquire().await.unwrap().forget();
    drop(first);

    let second = service.peer().request("second", None).await.unwrap();
    tokio::time::timeout(Duration::from_millis(100), auth.entered.acquire_many(2))
        .await
        .expect("cancellation control and the second data request must both react")
        .unwrap()
        .forget();
    drop(second);

    service.close(Duration::from_secs(1)).await.unwrap();
    server.abort();
}

#[tokio::test]
async fn cancelled_response_waiting_for_admission_drops_its_body() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    assert_eq!(
        super::http::cancelled_admission_without_ack_for_test()
            .await
            .unwrap(),
        InboundAdmission::Dropped
    );
}

#[tokio::test]
async fn ordinary_http_requests_have_bounded_parallel_admission() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let auth = std::sync::Arc::new(GateAuth {
        entered: tokio::sync::Semaphore::new(0),
        release: tokio::sync::Semaphore::new(0),
    });
    let transport = HttpTransport::new("http://127.0.0.1:1/mcp".into()).with_auth(auth.clone());
    let service = McpService::start(
        std::sync::Arc::new(TestHandler),
        32,
        32,
        4,
        move |channels, inbound, cancellation| transport.run(channels, inbound, cancellation),
    );
    let mut requests = Vec::new();
    for _ in 0..20 {
        requests.push(service.peer().request("ping", None).await.unwrap());
    }

    auth.entered.acquire_many(16).await.unwrap().forget();
    assert!(
        tokio::time::timeout(Duration::from_millis(50), auth.entered.acquire())
            .await
            .is_err(),
        "more than sixteen ordinary HTTP requests entered credential acquisition"
    );

    service.close(Duration::from_secs(1)).await.unwrap();
    drop(requests);
}

#[tokio::test]
async fn common_stream_is_replaced_when_session_rotates() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let sessions = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let opened = std::sync::Arc::new(tokio::sync::Notify::new());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let uri = format!("http://{}/mcp", listener.local_addr().unwrap());
    let router = axum::Router::new().route(
        "/mcp",
        axum::routing::any({
            let sessions = sessions.clone();
            let opened = opened.clone();
            move |method: Method, headers: HeaderMap, body: Bytes| {
                let sessions = sessions.clone();
                let opened = opened.clone();
                async move {
                    match method {
                        Method::POST => {
                            let body = std::str::from_utf8(&body).unwrap();
                            if body.contains(r#""method":"initialize""#) {
                                let mut response = Response::new(Body::from(
                                    r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-11-25","capabilities":{},"serverInfo":{"name":"fixture","version":"1"}}}"#,
                                ));
                                response.headers_mut().insert(
                                    header::CONTENT_TYPE,
                                    "application/json".parse().unwrap(),
                                );
                                response
                                    .headers_mut()
                                    .insert("mcp-session-id", "session-1".parse().unwrap());
                                response
                            } else if body.contains(r#""method":"ping""#) {
                                let mut response = Response::new(Body::from(
                                    r#"{"jsonrpc":"2.0","id":2,"result":{}}"#,
                                ));
                                response.headers_mut().insert(
                                    header::CONTENT_TYPE,
                                    "application/json".parse().unwrap(),
                                );
                                response
                                    .headers_mut()
                                    .insert("mcp-session-id", "session-2".parse().unwrap());
                                response
                            } else {
                                Response::builder()
                                    .status(StatusCode::ACCEPTED)
                                    .body(Body::empty())
                                    .unwrap()
                            }
                        }
                        Method::GET => {
                            sessions.lock().unwrap().push(
                                headers["mcp-session-id"]
                                    .to_str()
                                    .unwrap()
                                    .to_owned(),
                            );
                            opened.notify_waiters();
                            Response::builder()
                                .header(header::CONTENT_TYPE, "text/event-stream")
                                .body(Body::from_stream(futures::stream::pending::<
                                    Result<Bytes, std::convert::Infallible>,
                                >()))
                                .unwrap()
                        }
                        Method::DELETE => Response::new(Body::empty()),
                        _ => Response::builder()
                            .status(StatusCode::METHOD_NOT_ALLOWED)
                            .body(Body::empty())
                            .unwrap(),
                    }
                }
            }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let service = McpService::start(
        std::sync::Arc::new(TestHandler),
        4,
        4,
        4,
        move |channels, inbound, cancellation| {
            HttpTransport::new(uri.into()).run(channels, inbound, cancellation)
        },
    );

    service
        .initialize(
            document(r#"{"clientInfo":{"name":"test","version":"1"}}"#),
            Duration::from_secs(1),
        )
        .await
        .unwrap();
    wait_for_count(&sessions, &opened, 1).await;
    service
        .peer()
        .request("ping", None)
        .await
        .unwrap()
        .wait_with_timeout(Duration::from_secs(1))
        .await
        .unwrap();
    wait_for_count(&sessions, &opened, 2).await;

    assert_eq!(
        *sessions.lock().unwrap(),
        ["session-1".to_owned(), "session-2".to_owned()]
    );
    service.close(Duration::from_secs(1)).await.unwrap();
    server.abort();
}

#[tokio::test]
async fn common_stream_replays_auth_once_and_cleanup_reuses_the_latest_token() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let gets = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let deletes = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let opened = std::sync::Arc::new(tokio::sync::Notify::new());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let uri = format!("http://{}/mcp", listener.local_addr().unwrap());
    let router = axum::Router::new().route(
        "/mcp",
        axum::routing::any({
            let gets = gets.clone();
            let deletes = deletes.clone();
            let opened = opened.clone();
            move |method: Method, headers: HeaderMap, body: Bytes| {
                let gets = gets.clone();
                let deletes = deletes.clone();
                let opened = opened.clone();
                async move {
                    let token = headers
                        .get(header::AUTHORIZATION)
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or_default()
                        .to_owned();
                    match method {
                        Method::POST => {
                            let body = std::str::from_utf8(&body).unwrap();
                            if body.contains(r#""method":"initialize""#) {
                                let mut response = Response::new(Body::from(
                                    r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-11-25","capabilities":{},"serverInfo":{"name":"fixture","version":"1"}}}"#,
                                ));
                                response.headers_mut().insert(
                                    header::CONTENT_TYPE,
                                    "application/json".parse().unwrap(),
                                );
                                response
                                    .headers_mut()
                                    .insert("mcp-session-id", "session-1".parse().unwrap());
                                response
                            } else {
                                Response::builder()
                                    .status(StatusCode::ACCEPTED)
                                    .body(Body::empty())
                                    .unwrap()
                            }
                        }
                        Method::GET => {
                            gets.lock().unwrap().push(token.clone());
                            opened.notify_waiters();
                            if token == "Bearer stale" {
                                Response::builder()
                                    .status(StatusCode::UNAUTHORIZED)
                                    .header(header::WWW_AUTHENTICATE, "Bearer")
                                    .body(Body::empty())
                                    .unwrap()
                            } else {
                                Response::builder()
                                    .header(header::CONTENT_TYPE, "text/event-stream")
                                    .body(Body::from_stream(futures::stream::pending::<
                                        Result<Bytes, std::convert::Infallible>,
                                    >()))
                                    .unwrap()
                            }
                        }
                        Method::DELETE => {
                            deletes.lock().unwrap().push(token);
                            Response::new(Body::empty())
                        }
                        _ => Response::builder()
                            .status(StatusCode::METHOD_NOT_ALLOWED)
                            .body(Body::empty())
                            .unwrap(),
                    }
                }
            }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let auth = std::sync::Arc::new(RefreshAuth {
        token: std::sync::Mutex::new("stale"),
        refreshes: std::sync::atomic::AtomicUsize::new(0),
    });
    let transport = HttpTransport::new(uri.into()).with_auth(auth.clone());
    let service = McpService::start(
        std::sync::Arc::new(TestHandler),
        4,
        4,
        4,
        move |channels, inbound, cancellation| transport.run(channels, inbound, cancellation),
    );

    service
        .initialize(
            document(r#"{"clientInfo":{"name":"test","version":"1"}}"#),
            Duration::from_secs(1),
        )
        .await
        .unwrap();
    wait_for_count(&gets, &opened, 2).await;
    service.close(Duration::from_secs(1)).await.unwrap();

    assert_eq!(auth.refreshes.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(
        *gets.lock().unwrap(),
        ["Bearer stale".to_owned(), "Bearer fresh".to_owned()]
    );
    assert_eq!(*deletes.lock().unwrap(), ["Bearer fresh".to_owned()]);
    server.abort();
}

#[tokio::test]
async fn common_stream_resumes_from_the_latest_event_id() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let cursors = std::sync::Arc::new(std::sync::Mutex::new(Vec::<Option<String>>::new()));
    let opened = std::sync::Arc::new(tokio::sync::Notify::new());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let uri = format!("http://{}/mcp", listener.local_addr().unwrap());
    let router = axum::Router::new().route(
        "/mcp",
        axum::routing::any({
            let cursors = cursors.clone();
            let opened = opened.clone();
            move |method: Method, headers: HeaderMap, body: Bytes| {
                let cursors = cursors.clone();
                let opened = opened.clone();
                async move {
                    match method {
                        Method::POST => {
                            let body = std::str::from_utf8(&body).unwrap();
                            if body.contains(r#""method":"initialize""#) {
                                let mut response = Response::new(Body::from(
                                    r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-11-25","capabilities":{},"serverInfo":{"name":"fixture","version":"1"}}}"#,
                                ));
                                response.headers_mut().insert(
                                    header::CONTENT_TYPE,
                                    "application/json".parse().unwrap(),
                                );
                                response
                                    .headers_mut()
                                    .insert("mcp-session-id", "session-1".parse().unwrap());
                                response
                            } else {
                                Response::builder()
                                    .status(StatusCode::ACCEPTED)
                                    .body(Body::empty())
                                    .unwrap()
                            }
                        }
                        Method::GET => {
                            let cursor = headers
                                .get("last-event-id")
                                .and_then(|value| value.to_str().ok())
                                .map(str::to_owned);
                            let first = {
                                let mut cursors = cursors.lock().unwrap();
                                let first = cursors.is_empty();
                                cursors.push(cursor);
                                first
                            };
                            opened.notify_waiters();
                            let body = if first {
                                Body::from("id: cursor-1\nretry: 1\n\n")
                            } else {
                                Body::from_stream(futures::stream::pending::<
                                    Result<Bytes, std::convert::Infallible>,
                                >())
                            };
                            Response::builder()
                                .header(header::CONTENT_TYPE, "text/event-stream")
                                .body(body)
                                .unwrap()
                        }
                        Method::DELETE => Response::new(Body::empty()),
                        _ => Response::builder()
                            .status(StatusCode::METHOD_NOT_ALLOWED)
                            .body(Body::empty())
                            .unwrap(),
                    }
                }
            }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let service = McpService::start(
        std::sync::Arc::new(TestHandler),
        4,
        4,
        4,
        move |channels, inbound, cancellation| {
            HttpTransport::new(uri.into()).run(channels, inbound, cancellation)
        },
    );

    service
        .initialize(
            document(r#"{"clientInfo":{"name":"test","version":"1"}}"#),
            Duration::from_secs(1),
        )
        .await
        .unwrap();
    wait_for_count(&cursors, &opened, 2).await;

    assert_eq!(
        *cursors.lock().unwrap(),
        [None, Some("cursor-1".to_owned())]
    );
    service.close(Duration::from_secs(1)).await.unwrap();
    server.abort();
}

#[tokio::test]
async fn common_get_405_disables_the_stream_without_closing_the_transport() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let gets = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let opened = std::sync::Arc::new(tokio::sync::Notify::new());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let uri = format!("http://{}/mcp", listener.local_addr().unwrap());
    let router = axum::Router::new().route(
        "/mcp",
        axum::routing::any({
            let gets = gets.clone();
            let opened = opened.clone();
            move |method: Method, body: Bytes| {
                let gets = gets.clone();
                let opened = opened.clone();
                async move {
                    match method {
                        Method::POST => {
                            let Some((id, method)) = request_head(&body) else {
                                return Response::builder()
                                    .status(StatusCode::ACCEPTED)
                                    .body(Body::empty())
                                    .unwrap();
                            };
                            let result = if method == "initialize" {
                                legacy_initialize_result()
                            } else {
                                document("{}")
                            };
                            json_response(id, result, "session-1")
                        }
                        Method::GET => {
                            gets.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            opened.notify_waiters();
                            Response::builder()
                                .status(StatusCode::METHOD_NOT_ALLOWED)
                                .body(Body::empty())
                                .unwrap()
                        }
                        Method::DELETE => Response::new(Body::empty()),
                        _ => unreachable!(),
                    }
                }
            }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let service = McpService::start(
        std::sync::Arc::new(TestHandler),
        4,
        4,
        4,
        move |channels, inbound, cancellation| {
            HttpTransport::new(uri.into()).run(channels, inbound, cancellation)
        },
    );

    service
        .initialize(
            document(r#"{"clientInfo":{"name":"test","version":"1"}}"#),
            Duration::from_secs(1),
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(1), async {
        while gets.load(std::sync::atomic::Ordering::SeqCst) == 0 {
            opened.notified().await;
        }
    })
    .await
    .unwrap();
    service
        .peer()
        .request("ping", None)
        .await
        .unwrap()
        .wait_with_timeout(Duration::from_secs(1))
        .await
        .unwrap();

    assert_eq!(gets.load(std::sync::atomic::Ordering::SeqCst), 1);
    service.close(Duration::from_secs(1)).await.unwrap();
    server.abort();
}

#[tokio::test]
async fn common_get_404_disables_the_stream_and_preserves_initialized_ordering() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let order = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let opened = std::sync::Arc::new(tokio::sync::Notify::new());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let uri = format!("http://{}/mcp", listener.local_addr().unwrap());
    let router = axum::Router::new().route(
        "/mcp",
        axum::routing::any({
            let order = order.clone();
            let opened = opened.clone();
            move |method: Method, body: Bytes| {
                let order = order.clone();
                let opened = opened.clone();
                async move {
                    match method {
                        Method::POST => {
                            let Some((id, rpc_method)) = request_head(&body) else {
                                order.lock().unwrap().push("POST:initialized".into());
                                return Response::builder()
                                    .status(StatusCode::ACCEPTED)
                                    .body(Body::empty())
                                    .unwrap();
                            };
                            order.lock().unwrap().push(format!("POST:{rpc_method}"));
                            let result = if rpc_method == "initialize" {
                                legacy_initialize_result()
                            } else {
                                document("{}")
                            };
                            json_response(id, result, "session-404")
                        }
                        Method::GET => {
                            order.lock().unwrap().push("GET:common".into());
                            opened.notify_waiters();
                            Response::builder()
                                .status(StatusCode::NOT_FOUND)
                                .body(Body::from("Cannot GET /mcp"))
                                .unwrap()
                        }
                        Method::DELETE => Response::new(Body::empty()),
                        _ => unreachable!(),
                    }
                }
            }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let service = McpService::start(
        std::sync::Arc::new(TestHandler),
        4,
        4,
        4,
        move |channels, inbound, cancellation| {
            HttpTransport::new(uri.into()).run(channels, inbound, cancellation)
        },
    );

    service
        .initialize(
            document(r#"{"clientInfo":{"name":"test","version":"1"}}"#),
            Duration::from_secs(1),
        )
        .await
        .unwrap();
    service
        .peer()
        .request("ping", None)
        .await
        .unwrap()
        .wait_with_timeout(Duration::from_secs(1))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(1), async {
        while !order
            .lock()
            .unwrap()
            .iter()
            .any(|entry| entry == "GET:common")
        {
            opened.notified().await;
        }
    })
    .await
    .unwrap();

    let recorded = order.lock().unwrap().clone();
    let initialized_pos = recorded
        .iter()
        .position(|entry| entry == "POST:initialized")
        .unwrap();
    let ping_pos = recorded
        .iter()
        .position(|entry| entry == "POST:ping")
        .unwrap();
    assert!(
        initialized_pos < ping_pos,
        "notifications/initialized must settle before subsequent POST requests: {recorded:?}"
    );
    service.close(Duration::from_secs(1)).await.unwrap();
    server.abort();
}

#[tokio::test]
async fn common_stream_retries_transient_open_and_body_failures() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let gets = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let opened = std::sync::Arc::new(tokio::sync::Notify::new());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let uri = format!("http://{}/mcp", listener.local_addr().unwrap());
    let router = axum::Router::new().route(
        "/mcp",
        axum::routing::any({
            let gets = gets.clone();
            let opened = opened.clone();
            move |method: Method, body: Bytes| {
                let gets = gets.clone();
                let opened = opened.clone();
                async move {
                    match method {
                        Method::POST => {
                            let Some((id, _)) = request_head(&body) else {
                                return Response::builder()
                                    .status(StatusCode::ACCEPTED)
                                    .body(Body::empty())
                                    .unwrap();
                            };
                            json_response(id, legacy_initialize_result(), "session-1")
                        }
                        Method::GET => {
                            let attempt =
                                gets.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                            opened.notify_waiters();
                            match attempt {
                                1 => Response::builder()
                                    .status(StatusCode::SERVICE_UNAVAILABLE)
                                    .body(Body::empty())
                                    .unwrap(),
                                2 => Response::builder()
                                    .header(header::CONTENT_TYPE, "text/event-stream")
                                    .body(Body::from_stream(futures::stream::once(async {
                                        Err::<Bytes, _>(std::io::Error::other("dropped body"))
                                    })))
                                    .unwrap(),
                                _ => Response::builder()
                                    .header(header::CONTENT_TYPE, "text/event-stream")
                                    .body(Body::from_stream(futures::stream::pending::<
                                        Result<Bytes, std::io::Error>,
                                    >(
                                    )))
                                    .unwrap(),
                            }
                        }
                        Method::DELETE => Response::new(Body::empty()),
                        _ => unreachable!(),
                    }
                }
            }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let service = McpService::start(
        std::sync::Arc::new(TestHandler),
        4,
        4,
        4,
        move |channels, inbound, cancellation| {
            HttpTransport::new(uri.into()).run(channels, inbound, cancellation)
        },
    );

    service
        .initialize(
            document(r#"{"clientInfo":{"name":"test","version":"1"}}"#),
            Duration::from_secs(1),
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(6), async {
        while gets.load(std::sync::atomic::Ordering::SeqCst) < 3 {
            opened.notified().await;
        }
    })
    .await
    .unwrap();

    service.close(Duration::from_secs(1)).await.unwrap();
    server.abort();
}

#[tokio::test]
async fn response_stream_resumes_and_ignores_tail_failure_after_the_answer() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let resume_gets = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let response_id = std::sync::Arc::new(std::sync::Mutex::new(None::<McpRequestId>));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let uri = format!("http://{}/mcp", listener.local_addr().unwrap());
    let router = axum::Router::new().route(
        "/mcp",
        axum::routing::any({
            let resume_gets = resume_gets.clone();
            let response_id = response_id.clone();
            move |method: Method, headers: HeaderMap, body: Bytes| {
                let resume_gets = resume_gets.clone();
                let response_id = response_id.clone();
                async move {
                    match method {
                        Method::POST => {
                            let Some((id, method)) = request_head(&body) else {
                                return Response::builder()
                                    .status(StatusCode::ACCEPTED)
                                    .body(Body::empty())
                                    .unwrap();
                            };
                            if method == "tools/call" {
                                *response_id.lock().unwrap() = Some(id);
                                return Response::builder()
                                    .header(header::CONTENT_TYPE, "text/event-stream")
                                    .body(Body::from("id: response-1\n\n"))
                                    .unwrap();
                            }
                            let result = if method == "initialize" {
                                legacy_initialize_result()
                            } else {
                                document("{}")
                            };
                            json_response(id, result, "session-1")
                        }
                        Method::GET => {
                            let Some(cursor) = headers.get("last-event-id") else {
                                return Response::builder()
                                    .status(StatusCode::METHOD_NOT_ALLOWED)
                                    .body(Body::empty())
                                    .unwrap();
                            };
                            assert_eq!(cursor, "response-1");
                            resume_gets.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            let id = response_id.lock().unwrap().clone().unwrap();
                            let response = encode_outbound(&McpOutbound::Response {
                                id,
                                result: document(r#"{"content":[]}"#),
                                origin: None,
                            })
                            .unwrap();
                            let mut event = b"data: ".to_vec();
                            event.extend_from_slice(&response);
                            event.extend_from_slice(b"\n\n");
                            event.extend_from_slice(b"data: ");
                            event.extend(std::iter::repeat_n(b'x', 16 * 1024 * 1024 + 1));
                            event.extend_from_slice(b"\n\n");
                            Response::builder()
                                .header(header::CONTENT_TYPE, "text/event-stream")
                                .body(Body::from(event))
                                .unwrap()
                        }
                        Method::DELETE => Response::new(Body::empty()),
                        _ => unreachable!(),
                    }
                }
            }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let service = McpService::start(
        std::sync::Arc::new(TestHandler),
        4,
        4,
        4,
        move |channels, inbound, cancellation| {
            HttpTransport::new(uri.into()).run(channels, inbound, cancellation)
        },
    );

    service
        .initialize(
            document(r#"{"clientInfo":{"name":"test","version":"1"}}"#),
            Duration::from_secs(1),
        )
        .await
        .unwrap();
    let response = service
        .peer()
        .request("tools/call", Some(document(r#"{"name":"echo"}"#)))
        .await
        .unwrap()
        .wait_with_timeout(Duration::from_secs(4))
        .await;
    assert!(
        response.is_ok(),
        "response stream did not complete: {response:?}; resume GETs: {}",
        resume_gets.load(std::sync::atomic::Ordering::SeqCst)
    );
    service
        .peer()
        .request("ping", None)
        .await
        .unwrap()
        .wait_with_timeout(Duration::from_secs(1))
        .await
        .unwrap();

    assert_eq!(resume_gets.load(std::sync::atomic::Ordering::SeqCst), 1);
    service.close(Duration::from_secs(1)).await.unwrap();
    server.abort();
}

#[tokio::test]
async fn resumed_response_get_pins_server_request_responses_to_its_opening_session() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let initialize_count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let response_id = std::sync::Arc::new(std::sync::Mutex::new(None::<McpRequestId>));
    let response_session = std::sync::Arc::new(std::sync::Mutex::new(None::<String>));
    let response_protocol = std::sync::Arc::new(std::sync::Mutex::new(None::<String>));
    let response_seen = std::sync::Arc::new(tokio::sync::Notify::new());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let uri = format!("http://{}/mcp", listener.local_addr().unwrap());
    let router = axum::Router::new().route(
        "/mcp",
        axum::routing::any({
            let initialize_count = initialize_count.clone();
            let response_id = response_id.clone();
            let response_session = response_session.clone();
            let response_protocol = response_protocol.clone();
            let response_seen = response_seen.clone();
            move |method: Method, headers: HeaderMap, body: Bytes| {
                let initialize_count = initialize_count.clone();
                let response_id = response_id.clone();
                let response_session = response_session.clone();
                let response_protocol = response_protocol.clone();
                let response_seen = response_seen.clone();
                async move {
                    match method {
                        Method::POST => {
                            match McpProtocolCodec::standard().decode(body.to_vec()).unwrap() {
                                McpIncoming::Request { id, method, .. }
                                    if method == "initialize" =>
                                {
                                    let first = initialize_count
                                        .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                                        == 0;
                                    json_response(
                                        id,
                                        legacy_initialize_result(),
                                        if first {
                                            "initial-session"
                                        } else {
                                            "current-session"
                                        },
                                    )
                                }
                                McpIncoming::Request { id, method, .. }
                                    if method == "tools/call" =>
                                {
                                    *response_id.lock().unwrap() = Some(id);
                                    Response::builder()
                                        .header(header::CONTENT_TYPE, "text/event-stream")
                                        .body(Body::from("id: response-1\nretry: 0\n\n"))
                                        .unwrap()
                                }
                                McpIncoming::Notification { .. } => Response::builder()
                                    .status(StatusCode::ACCEPTED)
                                    .body(Body::empty())
                                    .unwrap(),
                                McpIncoming::Response { id, result, .. } => {
                                    assert_eq!(id.string_value(), Some("roots"));
                                    assert_eq!(result.get().as_bytes(), br#"{"roots":[]}"#);
                                    *response_session.lock().unwrap() = headers
                                        .get("mcp-session-id")
                                        .and_then(|value| value.to_str().ok())
                                        .map(str::to_owned);
                                    *response_protocol.lock().unwrap() = headers
                                        .get("mcp-protocol-version")
                                        .and_then(|value| value.to_str().ok())
                                        .map(str::to_owned);
                                    response_seen.notify_waiters();
                                    Response::builder()
                                        .status(StatusCode::ACCEPTED)
                                        .body(Body::empty())
                                        .unwrap()
                                }
                                message => panic!("unexpected client message: {message:?}"),
                            }
                        }
                        Method::GET if headers.contains_key("last-event-id") => {
                            assert_eq!(headers["last-event-id"], "response-1");
                            let response = encode_outbound(&McpOutbound::Response {
                                id: response_id.lock().unwrap().clone().unwrap(),
                                result: document(r#"{"content":[]}"#),
                                origin: None,
                            })
                            .unwrap();
                            let mut events =
                                b"data: {\"jsonrpc\":\"2.0\",\"id\":\"roots\",\"method\":\"roots/list\",\"params\":{}}\n\ndata: "
                                    .to_vec();
                            events.extend_from_slice(&response);
                            events.extend_from_slice(b"\n\n");
                            Response::builder()
                                .header(header::CONTENT_TYPE, "text/event-stream")
                                .header("mcp-session-id", "resumed-session")
                                .body(Body::from(events))
                                .unwrap()
                        }
                        Method::GET => Response::builder()
                            .status(StatusCode::METHOD_NOT_ALLOWED)
                            .body(Body::empty())
                            .unwrap(),
                        Method::DELETE => Response::new(Body::empty()),
                        _ => unreachable!(),
                    }
                }
            }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let handler = std::sync::Arc::new(GatedRootsHandler {
        origin: std::sync::Mutex::new(None),
        entered: tokio::sync::Semaphore::new(0),
        release: tokio::sync::Semaphore::new(0),
    });
    let service = McpService::start(
        handler.clone(),
        4,
        4,
        4,
        move |channels, inbound, cancellation| {
            HttpTransport::new(uri.into()).run(channels, inbound, cancellation)
        },
    );

    service
        .initialize(
            document(r#"{"clientInfo":{"name":"test","version":"1"}}"#),
            Duration::from_secs(1),
        )
        .await
        .unwrap();
    let call = service
        .peer()
        .request("tools/call", Some(document(r#"{"name":"echo"}"#)))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), handler.entered.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
    service
        .peer()
        .request(
            "initialize",
            Some(document(
                r#"{"clientInfo":{"name":"rotate","version":"1"}}"#,
            )),
        )
        .await
        .unwrap()
        .wait_with_timeout(Duration::from_secs(1))
        .await
        .unwrap();
    handler.release.add_permits(1);
    tokio::time::timeout(Duration::from_secs(1), response_seen.notified())
        .await
        .unwrap();
    call.wait_with_timeout(Duration::from_secs(1))
        .await
        .unwrap();

    assert_eq!(
        handler
            .origin
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|origin| origin.session())
            .map(AsRef::as_ref),
        Some("resumed-session")
    );
    assert_eq!(
        response_session.lock().unwrap().as_deref(),
        Some("resumed-session")
    );
    assert_eq!(
        response_protocol.lock().unwrap().as_deref(),
        Some("2025-11-25")
    );
    service.close(Duration::from_secs(1)).await.unwrap();
    server.abort();
}

#[tokio::test]
async fn response_sse_releases_post_admission_at_headers() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let posts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let second_opened = std::sync::Arc::new(tokio::sync::Notify::new());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let uri = format!("http://{}/mcp", listener.local_addr().unwrap());
    let router = axum::Router::new().route(
        "/mcp",
        axum::routing::post({
            let posts = posts.clone();
            let second_opened = second_opened.clone();
            move || {
                let posts = posts.clone();
                let second_opened = second_opened.clone();
                async move {
                    let opened = posts.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                    if opened == 2 {
                        second_opened.notify_waiters();
                    }
                    Response::builder()
                        .header(header::CONTENT_TYPE, "text/event-stream")
                        .body(Body::from_stream(futures::stream::pending::<
                            Result<Bytes, std::io::Error>,
                        >()))
                        .unwrap()
                }
            }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let transport = HttpTransport::new(uri.into()).with_max_concurrent_requests(1);
    let service = McpService::start(
        std::sync::Arc::new(TestHandler),
        4,
        4,
        4,
        move |channels, inbound, cancellation| transport.run(channels, inbound, cancellation),
    );

    let _first = service.peer().request("first", None).await.unwrap();
    let _second = service.peer().request("second", None).await.unwrap();
    tokio::time::timeout(Duration::from_secs(1), second_opened.notified())
        .await
        .expect("second POST opens while the first response body remains pending");

    service.close(Duration::from_secs(1)).await.unwrap();
    assert_eq!(posts.load(std::sync::atomic::Ordering::SeqCst), 2);
    server.abort();
}

#[tokio::test]
async fn setup_ping_uses_the_response_stream_opening_session() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let pong_seen = std::sync::Arc::new(tokio::sync::Notify::new());
    let pong_session = std::sync::Arc::new(std::sync::Mutex::new(None::<String>));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let uri = format!("http://{}/mcp", listener.local_addr().unwrap());
    let router = axum::Router::new().route(
        "/mcp",
        axum::routing::post({
            let pong_seen = pong_seen.clone();
            let pong_session = pong_session.clone();
            move |headers: HeaderMap, body: Bytes| {
                let pong_seen = pong_seen.clone();
                let pong_session = pong_session.clone();
                async move {
                    match McpProtocolCodec::standard().decode(body.to_vec()).unwrap() {
                        McpIncoming::Request { id, method, .. } if method == "initialize" => {
                            assert!(!headers.contains_key("mcp-method"));
                            let ping = b"data: {\"jsonrpc\":\"2.0\",\"id\":\"setup-ping\",\"method\":\"ping\"}\n\n".to_vec();
                            let response = encode_outbound(&McpOutbound::Response {
                                id,
                                result: legacy_initialize_result(),
                                origin: None,
                            })
                            .unwrap();
                            let mut result = b"data: ".to_vec();
                            result.extend_from_slice(&response);
                            result.extend_from_slice(b"\n\n");
                            let events = futures::stream::once(async move {
                                Ok::<_, std::io::Error>(Bytes::from(ping))
                            })
                            .chain(futures::stream::once(async move {
                                pong_seen.notified().await;
                                Ok::<_, std::io::Error>(Bytes::from(result))
                            }));
                            Response::builder()
                                .header(header::CONTENT_TYPE, "text/event-stream")
                                .header("mcp-session-id", "setup-session")
                                .body(Body::from_stream(events))
                                .unwrap()
                        }
                        McpIncoming::Response { id, .. }
                            if id.string_value() == Some("setup-ping") =>
                        {
                            *pong_session.lock().unwrap() = headers
                                .get("mcp-session-id")
                                .and_then(|value| value.to_str().ok())
                                .map(str::to_owned);
                            pong_seen.notify_waiters();
                            Response::builder()
                                .status(StatusCode::ACCEPTED)
                                .body(Body::empty())
                                .unwrap()
                        }
                        McpIncoming::Notification { .. } => Response::builder()
                            .status(StatusCode::ACCEPTED)
                            .body(Body::empty())
                            .unwrap(),
                        message => panic!("unexpected setup message: {message:?}"),
                    }
                }
            }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let service = McpService::start(
        std::sync::Arc::new(TestHandler),
        4,
        4,
        1,
        move |channels, inbound, cancellation| {
            HttpTransport::new(uri.into()).run(channels, inbound, cancellation)
        },
    );

    service
        .initialize(
            document(r#"{"clientInfo":{"name":"test","version":"1"}}"#),
            Duration::from_secs(1),
        )
        .await
        .unwrap();
    assert_eq!(
        pong_session.lock().unwrap().as_deref(),
        Some("setup-session")
    );

    service.close(Duration::from_secs(1)).await.unwrap();
    server.abort();
}

#[tokio::test]
async fn modern_private_transport_emits_cached_raw_standard_headers_and_protocol_only_cleanup() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let call_headers = std::sync::Arc::new(std::sync::Mutex::new(None::<HeaderMap>));
    let delete_headers = std::sync::Arc::new(std::sync::Mutex::new(None::<HeaderMap>));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let uri = format!("http://{}/mcp", listener.local_addr().unwrap());
    let router = axum::Router::new().route(
        "/mcp",
        axum::routing::any({
            let call_headers = call_headers.clone();
            let delete_headers = delete_headers.clone();
            move |method: Method, headers: HeaderMap, body: Bytes| {
                let call_headers = call_headers.clone();
                let delete_headers = delete_headers.clone();
                async move {
                    match method {
                        Method::POST => {
                            let message = McpProtocolCodec::standard().decode(body.to_vec()).unwrap();
                            match message {
                                McpIncoming::Request { id, method, .. }
                                    if method == "server/discover" =>
                                {
                                    assert_eq!(headers["mcp-method"], "server/discover");
                                    json_response(
                                        id,
                                        document(
                                            r#"{"resultType":"complete","supportedVersions":["2026-07-28"],"capabilities":{"tools":{}}}"#,
                                        ),
                                        "modern-session",
                                    )
                                }
                                McpIncoming::Request { id, method, .. }
                                    if method == "tools/list" =>
                                {
                                    json_response(
                                        id,
                                        document(
                                            r#"{"tools":[{"name":"echo","inputSchema":{"type":"object","properties":{"tenant":{"type":"string","x-mcp-header":"Tenant"},"count":{"type":"integer","x-mcp-header":"Count"},"enabled":{"type":"boolean","x-mcp-header":"Enabled"}}}},{"name":"invalid","inputSchema":{"type":"object","properties":{"nested":{"type":"object","properties":{"bad":{"type":"string","x-mcp-header":"Nested"}}}}}}]}"#,
                                        ),
                                        "modern-session",
                                    )
                                }
                                McpIncoming::Request { id, method, .. }
                                    if method == "tools/call" =>
                                {
                                    *call_headers.lock().unwrap() = Some(headers);
                                    json_response(id, document(r#"{"content":[]}"#), "modern-session")
                                }
                                McpIncoming::Notification { .. } => Response::builder()
                                    .status(StatusCode::ACCEPTED)
                                    .body(Body::empty())
                                    .unwrap(),
                                message => panic!("unexpected modern message: {message:?}"),
                            }
                        }
                        Method::GET => Response::builder()
                            .status(StatusCode::METHOD_NOT_ALLOWED)
                            .body(Body::empty())
                            .unwrap(),
                        Method::DELETE => {
                            *delete_headers.lock().unwrap() = Some(headers);
                            Response::new(Body::empty())
                        }
                        _ => unreachable!(),
                    }
                }
            }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let service = McpService::start(
        std::sync::Arc::new(TestHandler),
        4,
        4,
        4,
        move |channels, inbound, cancellation| {
            HttpTransport::new(uri.into()).run(channels, inbound, cancellation)
        },
    );

    service
        .discover(
            crate::discovery::DiscoveryRequest::new(),
            Duration::from_secs(1),
        )
        .await
        .unwrap();
    service
        .peer()
        .request("tools/list", None)
        .await
        .unwrap()
        .wait_with_timeout(Duration::from_secs(1))
        .await
        .unwrap();
    service
        .peer()
        .request(
            "tools/call",
            Some(document(
                r#"{"name":"echo","arguments":{"tenant":" a\r\nb ","count":7,"enabled":false,"nested":{"bad":"omit"}}}"#,
            )),
        )
        .await
        .unwrap()
        .wait_with_timeout(Duration::from_secs(1))
        .await
        .unwrap();

    let headers = call_headers.lock().unwrap().clone().unwrap();
    assert_eq!(headers["mcp-protocol-version"], "2026-07-28");
    assert_eq!(headers["mcp-method"], "tools/call");
    assert_eq!(headers["mcp-name"], "echo");
    assert_eq!(headers["mcp-param-tenant"], "=?base64?IGENCmIg?=");
    assert_eq!(headers["mcp-param-count"], "7");
    assert_eq!(headers["mcp-param-enabled"], "false");
    assert!(!headers.contains_key("mcp-param-nested"));

    service.close(Duration::from_secs(1)).await.unwrap();
    let cleanup = delete_headers.lock().unwrap().clone().unwrap();
    assert_eq!(cleanup["mcp-protocol-version"], "2026-07-28");
    assert!(!cleanup.contains_key("mcp-method"));
    server.abort();
}

#[tokio::test]
async fn malformed_response_sse_reports_the_error_and_continues() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let diagnostics = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let uri = format!("http://{}/mcp", listener.local_addr().unwrap());
    let router = axum::Router::new().route(
        "/mcp",
        axum::routing::any(move |method: Method, body: Bytes| async move {
            match method {
                Method::POST => {
                    let Some((id, method)) = request_head(&body) else {
                        return Response::builder()
                            .status(StatusCode::ACCEPTED)
                            .body(Body::empty())
                            .unwrap();
                    };
                    if method == "tools/call" {
                        let response = encode_outbound(&McpOutbound::Response {
                            id,
                            result: document(r#"{"content":[]}"#),
                            origin: None,
                        })
                        .unwrap();
                        let mut events = b"data: {malformed}\n\ndata: ".to_vec();
                        events.extend_from_slice(&response);
                        events.extend_from_slice(b"\n\n");
                        return Response::builder()
                            .header(header::CONTENT_TYPE, "text/event-stream")
                            .body(Body::from(events))
                            .unwrap();
                    }
                    json_response(id, legacy_initialize_result(), "session-1")
                }
                Method::GET => Response::builder()
                    .status(StatusCode::METHOD_NOT_ALLOWED)
                    .body(Body::empty())
                    .unwrap(),
                Method::DELETE => Response::new(Body::empty()),
                _ => unreachable!(),
            }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let observed = diagnostics.clone();
    let transport =
        HttpTransport::new(uri.into()).with_diagnostics(std::sync::Arc::new(move |error| {
            observed.lock().unwrap().push(error.to_string())
        }));
    let service = McpService::start(
        std::sync::Arc::new(TestHandler),
        4,
        4,
        4,
        move |channels, inbound, cancellation| transport.run(channels, inbound, cancellation),
    );

    service
        .initialize(
            document(r#"{"clientInfo":{"name":"test","version":"1"}}"#),
            Duration::from_secs(1),
        )
        .await
        .unwrap();
    service
        .peer()
        .request("tools/call", Some(document(r#"{"name":"echo"}"#)))
        .await
        .unwrap()
        .wait_with_timeout(Duration::from_secs(1))
        .await
        .unwrap();

    assert_eq!(diagnostics.lock().unwrap().len(), 1);
    service.close(Duration::from_secs(1)).await.unwrap();
    server.abort();
}

#[tokio::test]
async fn cancelled_response_does_not_open_a_resume_get_after_token_wait() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let resume_gets = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let cleanup_token = std::sync::Arc::new(std::sync::Mutex::new(None::<String>));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let uri = format!("http://{}/mcp", listener.local_addr().unwrap());
    let router = axum::Router::new().route(
        "/mcp",
        axum::routing::any({
            let resume_gets = resume_gets.clone();
            let cleanup_token = cleanup_token.clone();
            move |method: Method, headers: HeaderMap, body: Bytes| {
                let resume_gets = resume_gets.clone();
                let cleanup_token = cleanup_token.clone();
                async move {
                    match method {
                        Method::POST => {
                            let Some((id, method)) = request_head(&body) else {
                                return Response::builder()
                                    .status(StatusCode::ACCEPTED)
                                    .body(Body::empty())
                                    .unwrap();
                            };
                            if method == "tools/call" {
                                return Response::builder()
                                    .header(header::CONTENT_TYPE, "text/event-stream")
                                    .body(Body::from("id: response-1\n\n"))
                                    .unwrap();
                            }
                            json_response(id, legacy_initialize_result(), "session-1")
                        }
                        Method::GET if headers.contains_key("last-event-id") => {
                            resume_gets.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            Response::builder()
                                .header(header::CONTENT_TYPE, "text/event-stream")
                                .body(Body::from_stream(futures::stream::pending::<
                                    Result<Bytes, std::io::Error>,
                                >()))
                                .unwrap()
                        }
                        Method::GET => Response::builder()
                            .status(StatusCode::METHOD_NOT_ALLOWED)
                            .body(Body::empty())
                            .unwrap(),
                        Method::DELETE => {
                            *cleanup_token.lock().unwrap() = headers
                                .get(header::AUTHORIZATION)
                                .and_then(|value| value.to_str().ok())
                                .map(str::to_owned);
                            Response::new(Body::empty())
                        }
                        _ => unreachable!(),
                    }
                }
            }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let auth = std::sync::Arc::new(GateCallAuth {
        calls: std::sync::atomic::AtomicUsize::new(0),
        gate_call: 5,
        entered: tokio::sync::Semaphore::new(0),
        release: tokio::sync::Semaphore::new(0),
    });
    let transport = HttpTransport::new(uri.into()).with_auth(auth.clone());
    let service = McpService::start(
        std::sync::Arc::new(TestHandler),
        4,
        4,
        4,
        move |channels, inbound, cancellation| transport.run(channels, inbound, cancellation),
    );

    service
        .initialize(
            document(r#"{"clientInfo":{"name":"test","version":"1"}}"#),
            Duration::from_secs(1),
        )
        .await
        .unwrap();
    let request = service
        .peer()
        .request("tools/call", Some(document(r#"{"name":"echo"}"#)))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), auth.entered.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
    drop(request);
    auth.release.add_permits(1);
    tokio::time::sleep(Duration::from_millis(100)).await;

    assert_eq!(resume_gets.load(std::sync::atomic::Ordering::SeqCst), 0);
    service.close(Duration::from_secs(1)).await.unwrap();
    assert_eq!(
        cleanup_token.lock().unwrap().as_deref(),
        Some("Bearer fresh")
    );
    server.abort();
}

#[tokio::test]
async fn delayed_older_headers_cannot_restore_an_obsolete_session() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let slow_entered = std::sync::Arc::new(tokio::sync::Semaphore::new(0));
    let release_slow = std::sync::Arc::new(tokio::sync::Semaphore::new(0));
    let deleted_session = std::sync::Arc::new(std::sync::Mutex::new(None::<String>));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let uri = format!("http://{}/mcp", listener.local_addr().unwrap());
    let router = axum::Router::new().route(
        "/mcp",
        axum::routing::any({
            let slow_entered = slow_entered.clone();
            let release_slow = release_slow.clone();
            let deleted_session = deleted_session.clone();
            move |method: Method, headers: HeaderMap, body: Bytes| {
                let slow_entered = slow_entered.clone();
                let release_slow = release_slow.clone();
                let deleted_session = deleted_session.clone();
                async move {
                    match method {
                        Method::POST => {
                            let Some((id, method)) = request_head(&body) else {
                                return Response::builder()
                                    .status(StatusCode::ACCEPTED)
                                    .body(Body::empty())
                                    .unwrap();
                            };
                            if method == "slow" {
                                slow_entered.add_permits(1);
                                release_slow.acquire().await.unwrap().forget();
                            }
                            let session = match method.as_str() {
                                "initialize" => "session-1",
                                "slow" => "session-old",
                                "fast" => "session-new",
                                _ => "session-new",
                            };
                            let result = if method == "initialize" {
                                legacy_initialize_result()
                            } else {
                                document("{}")
                            };
                            json_response(id, result, session)
                        }
                        Method::GET => Response::builder()
                            .status(StatusCode::METHOD_NOT_ALLOWED)
                            .body(Body::empty())
                            .unwrap(),
                        Method::DELETE => {
                            *deleted_session.lock().unwrap() = headers
                                .get("mcp-session-id")
                                .and_then(|value| value.to_str().ok())
                                .map(str::to_owned);
                            Response::new(Body::empty())
                        }
                        _ => unreachable!(),
                    }
                }
            }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let service = McpService::start(
        std::sync::Arc::new(TestHandler),
        8,
        8,
        4,
        move |channels, inbound, cancellation| {
            HttpTransport::new(uri.into()).run(channels, inbound, cancellation)
        },
    );

    service
        .initialize(
            document(r#"{"clientInfo":{"name":"test","version":"1"}}"#),
            Duration::from_secs(1),
        )
        .await
        .unwrap();
    let slow = service.peer().request("slow", None).await.unwrap();
    slow_entered.acquire().await.unwrap().forget();
    service
        .peer()
        .request("fast", None)
        .await
        .unwrap()
        .wait_with_timeout(Duration::from_secs(1))
        .await
        .unwrap();
    release_slow.add_permits(1);
    slow.wait_with_timeout(Duration::from_secs(1))
        .await
        .unwrap();
    service.close(Duration::from_secs(1)).await.unwrap();

    assert_eq!(
        deleted_session.lock().unwrap().as_deref(),
        Some("session-new")
    );
    server.abort();
}

async fn wait_for_count<T>(
    values: &std::sync::Mutex<Vec<T>>,
    opened: &tokio::sync::Notify,
    expected: usize,
) {
    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            let notified = opened.notified();
            if values.lock().unwrap().len() >= expected {
                return;
            }
            notified.await;
        }
    })
    .await
    .expect("common stream opening");
}

struct TestHandler;

struct GatedRootsHandler {
    origin: std::sync::Mutex<Option<crate::peer::McpResponseOrigin>>,
    entered: tokio::sync::Semaphore,
    release: tokio::sync::Semaphore,
}

#[async_trait]
impl McpPeerHandler for GatedRootsHandler {
    async fn handle_request(
        &self,
        request: McpServerRequest,
    ) -> Result<Arc<RawValue>, McpHandlerError> {
        assert_eq!(request.method(), "roots/list");
        *self.origin.lock().unwrap() = request.origin().cloned();
        self.entered.add_permits(1);
        self.release.acquire().await.unwrap().forget();
        Ok(document(r#"{"roots":[]}"#))
    }

    async fn handle_progress(&self, _notification: McpNotification) {}

    async fn handle_notification(&self, _notification: McpNotification) {}
}

#[async_trait]
impl McpPeerHandler for TestHandler {
    async fn handle_request(
        &self,
        _request: McpServerRequest,
    ) -> Result<Arc<RawValue>, McpHandlerError> {
        panic!("unexpected server request")
    }

    async fn handle_progress(&self, _notification: McpNotification) {}

    async fn handle_notification(&self, _notification: McpNotification) {}
}

struct BlockingNotificationHandler {
    methods: std::sync::Mutex<Vec<String>>,
    first_entered: tokio::sync::Semaphore,
    release_first: tokio::sync::Semaphore,
}

#[async_trait]
impl McpPeerHandler for BlockingNotificationHandler {
    async fn handle_request(
        &self,
        _request: McpServerRequest,
    ) -> Result<Arc<RawValue>, McpHandlerError> {
        panic!("unexpected server request")
    }

    async fn handle_progress(&self, _notification: McpNotification) {}

    async fn handle_notification(&self, notification: McpNotification) {
        let first = {
            let mut methods = self.methods.lock().unwrap();
            methods.push(notification.method().to_owned());
            methods.len() == 1
        };
        if first {
            self.first_entered.add_permits(1);
            self.release_first.acquire().await.unwrap().forget();
        }
    }
}

#[test]
fn writes_one_complete_json_document_followed_by_one_lf() {
    let outbound = McpOutbound::Notification {
        method: "notifications/initialized".to_owned(),
        params: Some(document(r#"{"deep":[[[1]]]}"#)),
    };
    let encoded = encode_outbound(&outbound).unwrap();
    let framed = frame_outbound(&outbound).unwrap();

    assert_eq!(&framed[..framed.len() - 1], encoded.as_ref());
    assert_eq!(framed.last(), Some(&b'\n'));
    assert!(!framed[..framed.len() - 1].ends_with(b"\r"));
}

#[test]
fn bounded_stdio_lines_recover_after_oversize_and_malformed_input() {
    let limit = 128;
    let prefix = br#"{"jsonrpc":"2.0","method":"notice","params":{"pad":""#;
    let suffix = br#""}}"#;
    let mut exact = Vec::from(prefix.as_slice());
    exact.extend(std::iter::repeat_n(
        b'x',
        limit - prefix.len() - suffix.len(),
    ));
    exact.extend_from_slice(suffix);
    assert_eq!(exact.len(), limit);
    let valid = br#"{"jsonrpc":"2.0","method":"next"}"#;
    let mut input = exact.clone();
    input.push(b'\n');
    input.extend_from_slice(&vec![b'x'; limit + 1]);
    input.push(b'\n');
    input.extend_from_slice(b"{malformed}\n");
    input.extend_from_slice(valid);
    input.push(b'\n');

    let mut decoder = StdioLineDecoder::with_limit(limit);
    let mut events = Vec::new();
    for chunk in input.chunks(7) {
        events.extend(decoder.push(chunk));
    }
    events.extend(decoder.finish());

    let messages = events
        .iter()
        .filter_map(|event| match event {
            StdioLineEvent::Message(message) => Some(message.envelope().as_bytes()),
            StdioLineEvent::Diagnostic(_) => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(messages, [exact.as_slice(), valid.as_slice()]);
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(
                event,
                StdioLineEvent::Diagnostic(StdioDiagnostic::Oversized)
            ))
            .count(),
        1
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(
                event,
                StdioLineEvent::Diagnostic(StdioDiagnostic::Malformed(_))
            ))
            .count(),
        1
    );
}

#[test]
fn eof_drops_nonblank_incomplete_line_and_ignores_unicode_whitespace() {
    let valid = br#"{"jsonrpc":"2.0","method":"unterminated"}"#;
    let mut decoder = StdioLineDecoder::with_limit(1024);
    assert!(decoder.push(valid).is_empty());
    assert!(matches!(
        decoder.finish().as_slice(),
        [StdioLineEvent::Diagnostic(StdioDiagnostic::Incomplete)]
    ));

    let mut decoder = StdioLineDecoder::with_limit(1024);
    assert!(decoder.push(" \t\u{2003}\r".as_bytes()).is_empty());
    assert!(decoder.finish().is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn close_finishes_stdin_terminates_and_waits_for_the_child() {
    let _process_guard = support::process::process_test_guard().await;
    let capture = StderrCapture::default();
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let transport = StdioTransport::new(
        "/bin/sh",
        vec![
            "-c".to_owned(),
            "cat >/dev/null; echo final-marker >&2; trap '' TERM; while :; do sleep 1; done"
                .to_owned(),
        ],
    )
    .with_close_timeout(Duration::from_millis(50))
    .with_stderr(capture.clone())
    .with_started(started_tx);
    let service = McpService::start(
        std::sync::Arc::new(TestHandler),
        4,
        4,
        4,
        move |channels, inbound, cancellation| transport.run(channels, inbound, cancellation),
    );
    let pid = started_rx.await.unwrap();

    service.close(Duration::from_secs(1)).await.unwrap();
    assert!(capture.message("closed").contains("final-marker"));
    assert!(
        !std::process::Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap()
            .success()
    );
}

#[cfg(unix)]
#[tokio::test]
async fn natural_child_exit_kills_a_descendant_that_keeps_the_pipes_open() {
    let _process_guard = support::process::process_test_guard().await;
    let directory = tempfile::tempdir().unwrap();
    let pid_path = directory.path().join("descendant.pid");
    let transport = StdioTransport::new(
        "/bin/sh",
        vec![
            "-c".to_owned(),
            "/bin/sh -c 'trap \"\" TERM; while :; do sleep 1; done' & echo $! > \"$1\"; exit 0"
                .to_owned(),
            "mcp-stdio-test".to_owned(),
            pid_path.to_string_lossy().into_owned(),
        ],
    )
    .with_close_timeout(Duration::from_millis(100));
    let service = McpService::start(
        std::sync::Arc::new(TestHandler),
        4,
        4,
        4,
        move |channels, inbound, cancellation| transport.run(channels, inbound, cancellation),
    );
    let descendant = tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            if let Ok(pid) = std::fs::read_to_string(&pid_path)
                && let Ok(pid) = pid.trim().parse::<u32>()
            {
                break pid;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();

    tokio::time::timeout(Duration::from_secs(2), service.wait())
        .await
        .unwrap()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            let alive = std::process::Command::new("kill")
                .args(["-0", &descendant.to_string()])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .unwrap()
                .success();
            if !alive {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("descendant termination");
}

#[cfg(unix)]
#[tokio::test]
async fn natural_child_exit_settles_stdout_eof_before_transport_completion() {
    let _process_guard = support::process::process_test_guard().await;
    let diagnostics = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let observed = diagnostics.clone();
    let handler = std::sync::Arc::new(BlockingNotificationHandler {
        methods: std::sync::Mutex::new(Vec::new()),
        first_entered: tokio::sync::Semaphore::new(0),
        release_first: tokio::sync::Semaphore::new(0),
    });
    let (command, args) = support::process::fixture_command("raw-diagnostics");
    let transport = StdioTransport::new(command, args)
        .with_max_line_bytes(48)
        .with_diagnostics(std::sync::Arc::new(move |diagnostic| {
            observed.lock().unwrap().push(format!("{diagnostic:?}"));
        }));
    let service = McpService::start(
        handler.clone(),
        4,
        4,
        1,
        move |channels, inbound, cancellation| transport.run(channels, inbound, cancellation),
    );

    tokio::time::timeout(Duration::from_secs(1), handler.first_entered.acquire())
        .await
        .expect("first notification")
        .unwrap()
        .forget();
    tokio::time::sleep(Duration::from_millis(100)).await;
    handler.release_first.add_permits(1);
    tokio::time::timeout(Duration::from_secs(2), service.wait())
        .await
        .expect("natural completion")
        .unwrap();

    assert_eq!(
        handler.methods.lock().unwrap().as_slice(),
        ["one", "two", "three"]
    );
    let diagnostics = diagnostics.lock().unwrap();
    assert_eq!(
        diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.starts_with("Malformed"))
            .count(),
        1
    );
    assert_eq!(
        diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.as_str() == "Oversized")
            .count(),
        1
    );
    assert_eq!(
        diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.as_str() == "Incomplete")
            .count(),
        1
    );
}

#[tokio::test]
async fn shared_http_fixture_matches_current_and_pi_owned_transports() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let private = private_http_parity().await;
    let custom = Some(support::http::CUSTOM_HEADER_VALUE.to_owned());
    let expected = vec![
        support::http::HttpObservation {
            operation: "POST:initialize".to_owned(),
            session: None,
            protocol: None,
            custom: custom.clone(),
            cursor: None,
            body: Vec::new(),
        },
        support::http::HttpObservation {
            operation: "POST:notifications/initialized".to_owned(),
            session: Some("initial-session".to_owned()),
            protocol: Some("2025-11-25".to_owned()),
            custom: custom.clone(),
            cursor: None,
            body: Vec::new(),
        },
        support::http::HttpObservation {
            operation: "GET:common".to_owned(),
            session: Some("initial-session".to_owned()),
            protocol: Some("2025-11-25".to_owned()),
            custom: custom.clone(),
            cursor: None,
            body: Vec::new(),
        },
        support::http::HttpObservation {
            operation: "POST:ping".to_owned(),
            session: Some("initial-session".to_owned()),
            protocol: Some("2025-11-25".to_owned()),
            custom: custom.clone(),
            cursor: None,
            body: Vec::new(),
        },
        support::http::HttpObservation {
            operation: "GET:resume".to_owned(),
            session: Some("response-session".to_owned()),
            protocol: Some("2025-11-25".to_owned()),
            custom: custom.clone(),
            cursor: Some("response-1".to_owned()),
            body: Vec::new(),
        },
        support::http::HttpObservation {
            operation: "DELETE".to_owned(),
            session: Some("resumed-session".to_owned()),
            protocol: Some("2025-11-25".to_owned()),
            custom,
            cursor: None,
            body: Vec::new(),
        },
    ];
    assert_eq!(
        private
            .iter()
            .map(http_observation_without_body)
            .collect::<Vec<_>>(),
        expected
    );
    assert!(
        private
            .iter()
            .filter(|observation| observation.operation.starts_with("POST:"))
            .all(|observation| !observation.body.is_empty())
    );
}

#[cfg(unix)]
#[tokio::test]
async fn shared_stdio_fixture_matches_current_and_pi_owned_transports() {
    let _process_guard = support::process::process_test_guard().await;
    let (private, private_stderr, diagnostics) = private_stdio_parity(true).await;

    assert_eq!(
        private.methods,
        ["initialize", "notifications/initialized", "ping"]
    );
    assert!(private.all_lf);
    assert!(private.cwd_matches);
    assert_eq!(
        private.value.as_deref(),
        Some(support::process::PARITY_VALUE)
    );
    assert_eq!(private.home_present, Some(true));
    assert!(private.eof);
    assert!(private_stderr.contains("shared parity stderr"));
    assert_eq!(
        diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.starts_with("Malformed"))
            .count(),
        1
    );
    assert_eq!(
        diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.as_str() == "Oversized")
            .count(),
        1
    );

    let (isolated, _, _) = private_stdio_parity(false).await;
    assert_eq!(isolated.home_present, Some(false));
    assert_eq!(
        isolated.value.as_deref(),
        Some(support::process::PARITY_VALUE)
    );
    assert!(isolated.cwd_matches);
}

async fn private_http_parity() -> Vec<support::http::HttpObservation> {
    let fixture = support::http::HttpParityFixture::spawn().await;
    let headers = std::collections::HashMap::from([(
        http::HeaderName::from_static(support::http::CUSTOM_HEADER_NAME),
        http::HeaderValue::from_static(support::http::CUSTOM_HEADER_VALUE),
    )]);
    let transport = HttpTransport::new(fixture.url.clone().into())
        .with_headers(headers)
        .with_max_event_bytes(support::http::EVENT_LIMIT);
    let service = McpService::start(
        std::sync::Arc::new(TestHandler),
        4,
        4,
        4,
        move |channels, inbound, cancellation| transport.run(channels, inbound, cancellation),
    );
    service
        .initialize(
            document(r#"{"clientInfo":{"name":"parity","version":"1"}}"#),
            Duration::from_secs(2),
        )
        .await
        .unwrap();
    fixture.wait_for("GET:common").await;
    service
        .peer()
        .request("ping", None)
        .await
        .unwrap()
        .wait_with_timeout(Duration::from_secs(2))
        .await
        .unwrap();
    service.close(Duration::from_secs(2)).await.unwrap();
    fixture.wait_for("DELETE").await;
    fixture.normalized()
}

fn http_observation_without_body(
    observation: &support::http::HttpObservation,
) -> support::http::HttpObservation {
    let mut observation = observation.clone();
    observation.body.clear();
    observation
}

#[cfg(unix)]
async fn private_stdio_parity(
    inherit_env: bool,
) -> (support::process::StdioObservation, String, Vec<String>) {
    let cwd = tempfile::tempdir().unwrap();
    let log = cwd.path().join("stdio-parity.log");
    let (command, args) = support::process::fixture_command("parity");
    let stderr = StderrCapture::default();
    let diagnostics = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let observed = diagnostics.clone();
    let transport = StdioTransport::new(command, args)
        .with_cwd(cwd.path())
        .with_env(support::process::parity_env(&log))
        .with_inherit_env(inherit_env)
        .with_max_line_bytes(1024)
        .with_stderr(stderr.clone())
        .with_diagnostics(std::sync::Arc::new(move |diagnostic| {
            observed.lock().unwrap().push(format!("{diagnostic:?}"));
        }));
    let service = McpService::start(
        std::sync::Arc::new(TestHandler),
        4,
        4,
        4,
        move |channels, inbound, cancellation| transport.run(channels, inbound, cancellation),
    );
    service
        .initialize(
            document(r#"{"clientInfo":{"name":"parity","version":"1"}}"#),
            Duration::from_secs(2),
        )
        .await
        .unwrap();
    service
        .peer()
        .request("ping", None)
        .await
        .unwrap()
        .wait_with_timeout(Duration::from_secs(2))
        .await
        .unwrap();
    service.close(Duration::from_secs(2)).await.unwrap();
    wait_for_stdio_eof(&log).await;
    let stderr_message = stderr.message("stdio parity");
    let diagnostics = diagnostics.lock().unwrap().clone();
    (
        support::process::read_observation(&log, cwd.path()),
        stderr_message,
        diagnostics,
    )
}

#[cfg(unix)]
async fn wait_for_stdio_eof(log: &std::path::Path) {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if std::fs::read_to_string(log)
                .is_ok_and(|text| text.lines().any(|line| line == "eof=1"))
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("stdio parity child EOF");
}

#[tokio::test]
async fn shared_sse_transcript_preserves_bounded_events_and_pending_line_limit() {
    let chunks = support::http::split_sse_transcript();
    let raw_source = futures::stream::iter(
        chunks
            .into_iter()
            .map(Ok::<_, crate::http_client::SseError>),
    );
    let raw = crate::http_client::bounded_sse_chunks(raw_source, 12)
        .collect::<Vec<_>>()
        .await;
    let raw_events = raw
        .iter()
        .filter_map(|item| item.as_ref().ok())
        .map(|event| (event.id.clone(), event.retry, event.data.clone()))
        .collect::<Vec<_>>();
    assert_eq!(
        raw_events,
        vec![
            (Some("cursor".to_owned()), None, None),
            (None, Some(7), None),
            (Some("cursor".to_owned()), None, Some("first".to_owned())),
            (None, None, Some("second".to_owned())),
        ]
    );
    assert!(matches!(
        raw.last(),
        Some(Err(crate::http_client::SseError::PendingLineLimit {
            limit: 12
        }))
    ));
}

#[test]
fn outbound_codec_preserves_raw_leaves_and_exact_ids() {
    let id = McpProtocolCodec::standard().numeric_request_id(42).unwrap();
    let exact_string_id = match McpProtocolCodec::standard()
        .decode(br#"{"jsonrpc":"2.0","id":"a\u0062","result":null}"#.to_vec())
        .unwrap()
    {
        crate::protocol::McpIncoming::Response { id, .. } => id,
        _ => panic!("expected response"),
    };
    let cases = [
        (
            McpOutbound::Request {
                id: id.clone(),
                method: "tools/call".to_owned(),
                params: Some(document(r#"{"deep":[[[{"opaque":1}]]]}"#)),
                dispatch: CancellationToken::new(),
                recovery: None,
            },
            br#"{"jsonrpc":"2.0","id":42,"method":"tools/call","params":{"deep":[[[{"opaque":1}]]]}}"#.as_slice(),
        ),
        (
            McpOutbound::Notification {
                method: "notifications/progress".to_owned(),
                params: Some(document(r#"{"progressToken":"exact","value":[[[1]]]}"#)),
            },
            br#"{"jsonrpc":"2.0","method":"notifications/progress","params":{"progressToken":"exact","value":[[[1]]]}}"#.as_slice(),
        ),
        (
            McpOutbound::Response {
                id: exact_string_id,
                result: document(r#"{"content":[{"type":"text","text":"raw"}]}"#),
                origin: None,
            },
            br#"{"jsonrpc":"2.0","id":"a\u0062","result":{"content":[{"type":"text","text":"raw"}]}}"#.as_slice(),
        ),
        (
            McpOutbound::Error {
                id,
                error: McpHandlerError::new(
                    -32001,
                    "failed",
                    Some(document(r#"{"nested":[[["opaque"]]]}"#)),
                ),
                origin: None,
            },
            br#"{"jsonrpc":"2.0","id":42,"error":{"code":-32001,"message":"failed","data":{"nested":[[["opaque"]]]}}}"#.as_slice(),
        ),
    ];

    for (outbound, expected) in cases {
        let encoded = encode_outbound(&outbound).unwrap();
        assert_eq!(encoded.as_ref(), expected);
        assert!(!encoded.ends_with(b"\n"));
    }
}
