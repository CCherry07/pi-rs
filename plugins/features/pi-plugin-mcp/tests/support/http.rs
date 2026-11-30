use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::response::Response;
use serde_json::{Value, json};
use tokio::sync::Notify;

pub const CUSTOM_HEADER_NAME: &str = "x-pi-parity";
pub const CUSTOM_HEADER_VALUE: &str = "shared-fixture";
pub const EVENT_LIMIT: usize = 128;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpObservation {
    pub operation: String,
    pub session: Option<String>,
    pub protocol: Option<String>,
    pub custom: Option<String>,
    pub cursor: Option<String>,
    pub body: Vec<u8>,
}

pub struct HttpParityFixture {
    pub url: String,
    observations: Arc<Mutex<Vec<HttpObservation>>>,
    changed: Arc<Notify>,
    task: tokio::task::JoinHandle<()>,
}

impl HttpParityFixture {
    pub async fn spawn() -> Self {
        let observations = Arc::new(Mutex::new(Vec::new()));
        let changed = Arc::new(Notify::new());
        let response_id = Arc::new(Mutex::new(None::<String>));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let router = axum::Router::new().route(
            "/mcp",
            axum::routing::any({
                let observations = observations.clone();
                let changed = changed.clone();
                let response_id = response_id.clone();
                move |method: Method, headers: HeaderMap, body: Bytes| {
                    let observations = observations.clone();
                    let changed = changed.clone();
                    let response_id = response_id.clone();
                    async move {
                        let (operation, response) = match method {
                            Method::POST => {
                                let message: Value = serde_json::from_slice(&body).unwrap();
                                let rpc_method = message
                                    .get("method")
                                    .and_then(Value::as_str)
                                    .unwrap_or("response");
                                let operation = format!("POST:{rpc_method}");
                                let response = match rpc_method {
                                    "initialize" => json_response(
                                        message.get("id").unwrap(),
                                        json!({
                                            "protocolVersion": "2026-07-28",
                                            "capabilities": {},
                                            "serverInfo": {"name": "parity", "version": "1"}
                                        }),
                                        "initial-session",
                                    ),
                                    "notifications/initialized" => Response::builder()
                                        .status(StatusCode::ACCEPTED)
                                        .body(Body::empty())
                                        .unwrap(),
                                    "ping" => {
                                        *response_id.lock().unwrap() = Some(
                                            serde_json::to_string(message.get("id").unwrap())
                                                .unwrap(),
                                        );
                                        Response::builder()
                                            .header(header::CONTENT_TYPE, "text/event-stream")
                                            .header("mcp-session-id", "response-session")
                                            .body(Body::from("id: response-1\nretry: 0\n\n"))
                                            .unwrap()
                                    }
                                    method => panic!("unexpected parity POST method {method}"),
                                };
                                (operation, response)
                            }
                            Method::GET if headers.contains_key("last-event-id") => {
                                let id = response_id.lock().unwrap().clone().unwrap();
                                let mut events = format!(
                                    "data: {{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{}}}}\n\n"
                                )
                                .into_bytes();
                                events.extend_from_slice(b"data: ");
                                events.extend(std::iter::repeat_n(b'x', EVENT_LIMIT + 1));
                                events.extend_from_slice(b"\n\n");
                                (
                                    "GET:resume".to_owned(),
                                    Response::builder()
                                        .header(header::CONTENT_TYPE, "text/event-stream")
                                        .header("mcp-session-id", "resumed-session")
                                        .body(Body::from(events))
                                        .unwrap(),
                                )
                            }
                            Method::GET => (
                                "GET:common".to_owned(),
                                Response::builder()
                                    .status(StatusCode::METHOD_NOT_ALLOWED)
                                    .body(Body::empty())
                                    .unwrap(),
                            ),
                            Method::DELETE => ("DELETE".to_owned(), Response::new(Body::empty())),
                            _ => unreachable!(),
                        };
                        observations.lock().unwrap().push(HttpObservation {
                            operation,
                            session: text_header(&headers, "mcp-session-id"),
                            protocol: text_header(&headers, "mcp-protocol-version"),
                            custom: text_header(&headers, CUSTOM_HEADER_NAME),
                            cursor: text_header(&headers, "last-event-id"),
                            body: body.to_vec(),
                        });
                        changed.notify_waiters();
                        response
                    }
                }
            }),
        );
        let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        Self {
            url,
            observations,
            changed,
            task,
        }
    }

    pub async fn wait_for(&self, operation: &str) {
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let notified = self.changed.notified();
                if self
                    .observations
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|observation| observation.operation == operation)
                {
                    return;
                }
                notified.await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("parity fixture did not observe {operation}"));
    }

    pub fn normalized(&self) -> Vec<HttpObservation> {
        let mut observations = self.observations.lock().unwrap().clone();
        observations.sort_by_key(|observation| operation_rank(&observation.operation));
        observations
    }
}

impl Drop for HttpParityFixture {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub fn split_sse_transcript() -> Vec<Vec<u8>> {
    vec![
        b"id: cursor\r".to_vec(),
        b"\nretry: 7\n".to_vec(),
        b"data: first\n\ndata: second\n\n".to_vec(),
        b": 12345678".to_vec(),
        b"901234\n".to_vec(),
    ]
}

fn json_response(id: &Value, result: Value, session: &str) -> Response {
    Response::builder()
        .header(header::CONTENT_TYPE, "application/json")
        .header("mcp-session-id", session)
        .body(Body::from(
            serde_json::to_vec(&json!({"jsonrpc": "2.0", "id": id, "result": result})).unwrap(),
        ))
        .unwrap()
}

fn text_header(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

fn operation_rank(operation: &str) -> usize {
    match operation {
        "POST:initialize" => 0,
        "POST:notifications/initialized" => 1,
        "GET:common" => 2,
        "POST:ping" => 3,
        "GET:resume" => 4,
        "DELETE" => 5,
        operation => panic!("unexpected parity observation {operation}"),
    }
}
