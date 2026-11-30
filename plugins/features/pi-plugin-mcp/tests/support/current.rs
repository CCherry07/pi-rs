use std::sync::Arc;
use std::time::Duration;

use rmcp::ClientHandler;
use rmcp::model::{ClientJsonRpcMessage, CustomNotification, ServerResult};
use rmcp::service::{ClientLifecycleMode, ClientServiceExt, NotificationContext, RoleClient};
use rmcp::transport::TokioChildProcess;
use rmcp::transport::async_rw::JsonRpcMessageCodec;
use serde_json::json;
use tokio_util::bytes::BytesMut;
use tokio_util::codec::Decoder;

use super::{differential, http, process};
use crate::diagnostics::StderrCapture;
use crate::http_client::PiHttpClient;
use crate::http_transport::{HttpTransportConfig, PiHttpTransport};

#[derive(Clone)]
struct BlockingLoggingHandler {
    entered: Arc<tokio::sync::Semaphore>,
    release: Arc<tokio::sync::Semaphore>,
}

impl ClientHandler for BlockingLoggingHandler {
    async fn on_custom_notification(
        &self,
        _notification: CustomNotification,
        _context: NotificationContext<RoleClient>,
    ) {
        self.entered.add_permits(1);
        self.release.acquire().await.unwrap().forget();
    }
}

pub async fn http_parity() -> Vec<http::HttpObservation> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let fixture = http::HttpParityFixture::spawn().await;
    let mut config = HttpTransportConfig::with_uri(fixture.url.clone());
    config.custom_headers.insert(
        ::http::HeaderName::from_static(http::CUSTOM_HEADER_NAME),
        ::http::HeaderValue::from_static(http::CUSTOM_HEADER_VALUE),
    );
    config.max_sse_event_size = http::EVENT_LIMIT;
    let mut service = tokio::time::timeout(
        Duration::from_secs(3),
        ().serve_with_lifecycle(
            PiHttpTransport::with_client(PiHttpClient::new(), config),
            ClientLifecycleMode::Initialize,
        ),
    )
    .await
    .unwrap()
    .unwrap();
    fixture.wait_for("GET:common").await;
    let response = service
        .peer()
        .send_request(serde_json::from_value(json!({"method": "ping"})).unwrap())
        .await
        .unwrap();
    assert!(matches!(response, ServerResult::EmptyResult(_)));
    service
        .close_with_timeout(Duration::from_secs(2))
        .await
        .unwrap()
        .unwrap();
    fixture.wait_for("DELETE").await;
    fixture.normalized()
}

pub async fn setup_ping_characterization(url: String) {
    let mut service = tokio::time::timeout(
        Duration::from_secs(3),
        ().serve_with_lifecycle(
            PiHttpTransport::with_client(PiHttpClient::new(), HttpTransportConfig::with_uri(url)),
            ClientLifecycleMode::Initialize,
        ),
    )
    .await
    .unwrap()
    .unwrap();
    service
        .close_with_timeout(Duration::from_secs(2))
        .await
        .unwrap()
        .unwrap();
}

pub async fn successful_header_before_body_failure(fixture: &differential::HeaderFailureFixture) {
    let mut service = ()
        .serve_with_lifecycle(
            PiHttpTransport::with_client(
                PiHttpClient::new(),
                HttpTransportConfig::with_uri(fixture.server.url.clone()),
            ),
            ClientLifecycleMode::Initialize,
        )
        .await
        .unwrap();
    fixture.wait_common().await;
    let response = service
        .peer()
        .send_request(serde_json::from_value(json!({"method":"ping"})).unwrap())
        .await
        .unwrap();
    assert!(matches!(response, ServerResult::EmptyResult(_)));
    service.close().await.unwrap();
}

pub async fn modern_headers(url: String) {
    let mut service = ()
        .serve_with_lifecycle(
            PiHttpTransport::with_client(PiHttpClient::new(), HttpTransportConfig::with_uri(url)),
            ClientLifecycleMode::Initialize,
        )
        .await
        .unwrap();
    service
        .peer()
        .send_request(serde_json::from_value(json!({"method":"tools/list"})).unwrap())
        .await
        .unwrap();
    service
        .peer()
        .send_request(
            serde_json::from_value(json!({"method":"tools/call","params":{
                "name":"echo","arguments":{"tenant":"日本語"}
            }}))
            .unwrap(),
        )
        .await
        .unwrap();
    service.close().await.unwrap();
}

pub async fn static_auth_rejection(url: String) {
    let mut config = HttpTransportConfig::with_uri(url);
    config.custom_headers.insert(
        ::http::header::AUTHORIZATION,
        differential::STATIC_AUTHORIZATION.parse().unwrap(),
    );
    assert!(
        tokio::time::timeout(
            Duration::from_secs(2),
            ().serve_with_lifecycle(
                PiHttpTransport::with_client(PiHttpClient::new(), config),
                ClientLifecycleMode::Initialize,
            ),
        )
        .await
        .unwrap()
        .is_err()
    );
}

pub fn decode_cr_transcript(chunks: &[Vec<u8>], limit: usize) -> Vec<&'static str> {
    let mut codec = JsonRpcMessageCodec::<ClientJsonRpcMessage>::new_with_max_length(limit);
    let mut buffer = BytesMut::new();
    let mut observed = Vec::new();
    for chunk in chunks {
        buffer.extend_from_slice(chunk);
        loop {
            match codec.decode(&mut buffer) {
                Ok(Some(_)) => observed.push("message"),
                Ok(None) => break,
                Err(rmcp::transport::async_rw::JsonRpcMessageCodecError::MaxLineLengthExceeded) => {
                    observed.push("oversized")
                }
                Err(error) => panic!("unexpected current codec error: {error}"),
            }
        }
    }
    observed
}

#[cfg(unix)]
pub async fn stdio_stderr_before_handshake_failure() -> String {
    let (command, args) = process::fixture_command("boot");
    let mut child = tokio::process::Command::new(command);
    child.args(args);
    let (transport, captured) = TokioChildProcess::builder(child)
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let stderr = StderrCapture::default();
    stderr.start(captured.unwrap());
    assert!(
        tokio::time::timeout(
            Duration::from_secs(2),
            ().serve_with_lifecycle(transport, ClientLifecycleMode::Initialize),
        )
        .await
        .unwrap()
        .is_err()
    );
    stderr.finish().await;
    stderr.message("shared stderr failure")
}

#[cfg(unix)]
pub async fn stdio_stderr_after_disconnect() -> String {
    let directory = tempfile::tempdir().unwrap();
    let log = directory.path().join("post-init-disconnect.log");
    let (command, args) = process::fixture_command("post-init-disconnect");
    let mut child = tokio::process::Command::new(command);
    child.args(args).envs(process::lifecycle_env(&log));
    let (transport, captured) = TokioChildProcess::builder(child)
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let stderr = StderrCapture::default();
    stderr.start(captured.unwrap());
    let service = tokio::time::timeout(
        Duration::from_secs(2),
        ().serve_with_lifecycle(transport, ClientLifecycleMode::Initialize),
    )
    .await
    .unwrap()
    .unwrap();
    process::wait_for_stage(&log, "stderr-written").await;
    let _ = tokio::time::timeout(Duration::from_secs(2), service.waiting())
        .await
        .unwrap();
    stderr.finish().await;
    stderr.message("post-initialize disconnect")
}

#[cfg(unix)]
pub async fn stdio_blocked_stdout_lifecycle() {
    let directory = tempfile::tempdir().unwrap();
    let log = directory.path().join("blocked-stdout.log");
    let (command, args) = process::fixture_command("blocked-stdout");
    let mut child = tokio::process::Command::new(command);
    child.args(args).envs(process::lifecycle_env(&log));
    let (transport, _) = TokioChildProcess::builder(child).spawn().unwrap();
    let handler = BlockingLoggingHandler {
        entered: Arc::new(tokio::sync::Semaphore::new(0)),
        release: Arc::new(tokio::sync::Semaphore::new(0)),
    };
    let mut service = tokio::time::timeout(
        Duration::from_secs(2),
        handler
            .clone()
            .serve_with_lifecycle(transport, ClientLifecycleMode::Initialize),
    )
    .await
    .unwrap()
    .unwrap();
    process::wait_for_stage(&log, "stdout-started").await;
    tokio::time::timeout(Duration::from_secs(2), handler.entered.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        !process::stage_recorded(&log, "stdout-finished"),
        "current stdio fixture must still be blocked on stdout"
    );
    service
        .close_with_timeout(Duration::from_secs(2))
        .await
        .unwrap();
    handler.release.add_permits(1);
    process::wait_for_process_exit(&log).await;
}

#[cfg(unix)]
pub async fn stdio_lifecycle(mode: &str, drop_only: bool) -> bool {
    let directory = tempfile::tempdir().unwrap();
    let log = directory.path().join(format!("{mode}.log"));
    let (command, args) = process::fixture_command(mode);
    let mut child = tokio::process::Command::new(command);
    child.args(args).envs(process::lifecycle_env(&log));
    let (transport, _) = TokioChildProcess::builder(child).spawn().unwrap();
    let mut service = tokio::time::timeout(
        Duration::from_secs(2),
        ().serve_with_lifecycle(transport, ClientLifecycleMode::Initialize),
    )
    .await
    .unwrap()
    .unwrap();
    process::wait_for_stage(&log, "initialized").await;
    let blocked = if mode == "blocked-close" {
        process::wait_for_stage(&log, "blocked-stdin").await;
        let peer = service.peer().clone();
        Some(tokio::spawn(async move {
            peer.send_request(
                serde_json::from_value(json!({
                    "method":"blocked/write",
                    "params":{"data":"x".repeat(8 * 1024 * 1024)}
                }))
                .unwrap(),
            )
            .await
        }))
    } else {
        None
    };
    if blocked.is_some() {
        process::wait_for_stage(&log, "stdin-buffered").await;
        let buffered = process::recorded_usize(&log, "stdin-buffered");
        assert!(buffered > 0 && buffered < 8 * 1024 * 1024);
    }
    if drop_only {
        process::wait_for_stage(&log, "descendant-started").await;
        drop(service);
        let exited =
            process::wait_for_process_exit_within(&log, std::time::Duration::from_millis(250))
                .await;
        if !exited {
            process::terminate_fixture(&log).await;
        }
        let descendant_exited =
            process::wait_for_descendant_exit_within(&log, Duration::from_millis(250)).await;
        if !descendant_exited {
            process::terminate_descendant(&log).await;
        }
        descendant_exited
    } else {
        let _ = service.close_with_timeout(Duration::from_secs(2)).await;
        if let Some(blocked) = blocked {
            blocked.abort();
            let _ = blocked.await;
        }
        drop(service);
        let exited = process::wait_for_process_exit_within(&log, Duration::from_millis(250)).await;
        if !exited {
            process::terminate_fixture(&log).await;
        }
        exited
    }
}

#[cfg(unix)]
pub async fn stdio_parity() -> (process::StdioObservation, String) {
    let cwd = tempfile::tempdir().unwrap();
    let log = cwd.path().join("stdio-parity.log");
    let (command, args) = process::fixture_command("parity");
    let mut child = tokio::process::Command::new(command);
    child
        .args(args)
        .current_dir(cwd.path())
        .envs(process::parity_env(&log));
    let (transport, captured) = TokioChildProcess::builder(child)
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let stderr = StderrCapture::default();
    stderr.start(captured.unwrap());
    let mut service = tokio::time::timeout(
        Duration::from_secs(3),
        ().serve_with_lifecycle(transport, ClientLifecycleMode::Initialize),
    )
    .await
    .unwrap()
    .unwrap();
    let response = service
        .peer()
        .send_request(serde_json::from_value(json!({"method": "ping"})).unwrap())
        .await
        .unwrap();
    assert!(matches!(response, ServerResult::EmptyResult(_)));
    service
        .close_with_timeout(Duration::from_secs(2))
        .await
        .unwrap()
        .unwrap();
    wait_for_stdio_eof(&log).await;
    stderr.finish().await;
    (
        process::read_observation(&log, cwd.path()),
        stderr.message("stdio parity"),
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
    .expect("current stdio parity child EOF");
}
