use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use http::{HeaderValue, StatusCode, header};
use pi_core::json::{JsonBudget, JsonDocument, JsonPolicy};

use super::http::HttpTransport;
use super::stdio::{StdioDiagnostic, StdioLineDecoder, StdioLineEvent, StdioTransport};
use crate::diagnostics::StderrCapture;
use crate::peer::{McpHandlerError, McpNotification, McpPeer, McpPeerHandler, McpServerRequest};
use crate::service::McpService;

use super::test_support as support;

static TEST_JSON: JsonPolicy = JsonPolicy::new(
    "mcp.transport.m8-parity",
    16 * 1024 * 1024,
    16 * 1024 * 1024,
    Duration::from_secs(5),
);

struct TestHandler;

#[async_trait]
impl McpPeerHandler for TestHandler {
    async fn handle_request(
        &self,
        _request: McpServerRequest,
    ) -> Result<JsonDocument, McpHandlerError> {
        panic!("unexpected server request")
    }

    async fn handle_progress(&self, _notification: McpNotification) {}

    async fn handle_notification(&self, _notification: McpNotification) {}
}

fn document(raw: &str) -> JsonDocument {
    let mut budget = JsonBudget::start(&TEST_JSON, None).unwrap();
    JsonDocument::parse_owned(raw.as_bytes().to_vec(), &mut budget).unwrap()
}

fn service(transport: HttpTransport) -> McpService {
    McpService::start(
        Arc::new(TestHandler),
        4,
        4,
        4,
        move |channels, inbound, cancellation| transport.run(channels, inbound, cancellation),
    )
}

fn stdio_service(transport: StdioTransport) -> McpService {
    McpService::start(
        Arc::new(TestHandler),
        4,
        4,
        4,
        move |channels, inbound, cancellation| transport.run(channels, inbound, cancellation),
    )
}

async fn initialize(service: &McpService) {
    service
        .initialize(
            document(r#"{"clientInfo":{"name":"m8-parity","version":"1"}}"#),
            Duration::from_secs(2),
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn shared_setup_ping_transcript_characterizes_sdk_and_private_ownership() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let current = support::differential::SetupPingFixture::spawn().await;
    support::current::setup_ping_characterization(current.server.url.clone()).await;
    assert_eq!(current.pongs(), 1, "current worker answers the setup Ping");

    let private = support::differential::SetupPingFixture::spawn().await;
    let service = service(HttpTransport::new(private.server.url.clone().into()));
    initialize(&service).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    service.close(Duration::from_secs(2)).await.unwrap();
    assert_eq!(private.pongs(), 1, "private owner answers the setup Ping");
}

#[tokio::test]
async fn shared_success_headers_precede_invalid_ack_body_on_both_transports() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let current = support::differential::HeaderFailureFixture::spawn().await;
    support::current::successful_header_before_body_failure(&current).await;
    assert_eq!(
        current.ping_session().as_deref(),
        Some("captured-before-body")
    );

    let private = support::differential::HeaderFailureFixture::spawn().await;
    let service = service(HttpTransport::new(private.server.url.clone().into()));
    initialize(&service).await;
    private.wait_common().await;
    service
        .peer()
        .request("ping", None)
        .await
        .unwrap()
        .wait_with_timeout(Duration::from_secs(2))
        .await
        .unwrap();
    service.close(Duration::from_secs(2)).await.unwrap();
    assert_eq!(
        private.ping_session().as_deref(),
        Some("captured-before-body")
    );
}

#[tokio::test]
async fn shared_modern_header_transcript_matches_current_and_private_transports() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let current = support::differential::ModernHeadersFixture::spawn().await;
    support::current::modern_headers(current.server.url.clone()).await;
    let current = current.call();

    let private = support::differential::ModernHeadersFixture::spawn().await;
    let service = service(HttpTransport::new(private.server.url.clone().into()));
    initialize(&service).await;
    service
        .peer()
        .request("tools/list", None)
        .await
        .unwrap()
        .wait_with_timeout(Duration::from_secs(2))
        .await
        .unwrap();
    service
        .peer()
        .request(
            "tools/call",
            Some(document(
                r#"{"name":"echo","arguments":{"tenant":"日本語"}}"#,
            )),
        )
        .await
        .unwrap()
        .wait_with_timeout(Duration::from_secs(2))
        .await
        .unwrap();
    service.close(Duration::from_secs(2)).await.unwrap();
    let private = private.call();

    assert_eq!(current, private);
    assert_eq!(current.protocol.as_deref(), Some("2026-07-28"));
    assert_eq!(current.method.as_deref(), Some("tools/call"));
    assert_eq!(current.name.as_deref(), Some("echo"));
    assert_eq!(current.tenant.as_deref(), Some("=?base64?5pel5pys6Kqe?="));
}

#[tokio::test]
async fn shared_static_auth_rejection_matrix_never_replays() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let cases = [
        (StatusCode::UNAUTHORIZED, Some("Bearer")),
        (StatusCode::FORBIDDEN, None),
        (
            StatusCode::FORBIDDEN,
            Some("Bearer error=\"insufficient_scope\""),
        ),
    ];
    for (status, challenge) in cases {
        let current = support::differential::AuthRejectionFixture::spawn(status, challenge).await;
        support::current::static_auth_rejection(current.server.url.clone()).await;
        assert_eq!(current.requests(), 1);
        assert_eq!(
            current.authorization(),
            [Some(support::differential::STATIC_AUTHORIZATION.to_owned())]
        );

        let private = support::differential::AuthRejectionFixture::spawn(status, challenge).await;
        let headers = HashMap::from([(
            header::AUTHORIZATION,
            HeaderValue::from_static(support::differential::STATIC_AUTHORIZATION),
        )]);
        let service = service(
            HttpTransport::new(private.server.url.clone().into())
                .with_headers(headers)
                .with_static_auth(),
        );
        assert!(
            service
                .initialize(
                    document(r#"{"clientInfo":{"name":"auth-parity","version":"1"}}"#),
                    Duration::from_secs(2),
                )
                .await
                .is_err()
        );
        let _ = service.close(Duration::from_secs(2)).await;
        assert_eq!(private.requests(), 1);
        assert_eq!(
            private.authorization(),
            [Some(support::differential::STATIC_AUTHORIZATION.to_owned())]
        );
    }
}

#[test]
fn shared_cr_line_transcript_matches_current_and_private_bounds() {
    let limit = 96;
    let chunks = support::differential::cr_line_transcript(limit);
    let current = support::current::decode_cr_transcript(&chunks, limit);
    let mut decoder = StdioLineDecoder::with_limit(limit);
    let private = chunks
        .iter()
        .flat_map(|chunk| decoder.push(chunk))
        .map(|event| match event {
            StdioLineEvent::Message(_) => "message",
            StdioLineEvent::Diagnostic(StdioDiagnostic::Oversized) => "oversized",
            StdioLineEvent::Diagnostic(StdioDiagnostic::Malformed(_)) => "malformed",
            StdioLineEvent::Diagnostic(StdioDiagnostic::Incomplete) => "incomplete",
        })
        .collect::<Vec<_>>();

    assert_eq!(current, ["message", "oversized", "message"]);
    assert_eq!(current, private);
}

#[cfg(unix)]
#[tokio::test]
async fn shared_stderr_fixture_is_settled_before_handshake_failure_returns() {
    let _process_guard = support::process::process_test_guard().await;
    let current = support::current::stdio_stderr_before_handshake_failure().await;

    let (command, args) = support::process::fixture_command("boot");
    let stderr = StderrCapture::default();
    let service = stdio_service(StdioTransport::new(command, args).with_stderr(stderr.clone()));
    assert!(
        service
            .initialize(
                document(r#"{"clientInfo":{"name":"stderr-parity","version":"1"}}"#),
                Duration::from_secs(2),
            )
            .await
            .is_err()
    );
    let _ = service.wait().await;
    let private = stderr.message("shared stderr failure");

    for message in [&current, &private] {
        assert!(message.contains("configuration unavailable"));
        assert!(message.contains("last diagnostic line"));
    }
}

#[cfg(unix)]
#[tokio::test]
async fn shared_stderr_fixture_is_settled_after_initialized_disconnect() {
    let _process_guard = support::process::process_test_guard().await;
    let current = support::current::stdio_stderr_after_disconnect().await;

    let directory = tempfile::tempdir().unwrap();
    let log = directory.path().join("post-init-disconnect.log");
    let (command, args) = support::process::fixture_command("post-init-disconnect");
    let stderr = StderrCapture::default();
    let transport = StdioTransport::new(command, args)
        .with_env(support::process::lifecycle_env(&log))
        .with_stderr(stderr.clone());
    let service = stdio_service(transport);
    initialize(&service).await;
    support::process::wait_for_stage(&log, "stderr-written").await;
    let _ = service.wait().await;
    let private = stderr.message("post-initialize disconnect");

    for message in [&current, &private] {
        assert!(message.contains("post-initialize diagnostic"));
        assert!(message.contains("last disconnect line"));
    }
}

#[cfg(unix)]
#[tokio::test]
async fn shared_natural_exit_fixture_settles_with_concurrent_close() {
    let _process_guard = support::process::process_test_guard().await;
    assert!(support::current::stdio_lifecycle("natural-close", false).await);
    private_stdio_lifecycle("natural-close", false).await;
}

#[cfg(unix)]
#[tokio::test]
async fn shared_blocked_io_fixture_is_cancelled_and_joined() {
    let _process_guard = support::process::process_test_guard().await;
    let _current_exited = support::current::stdio_lifecycle("blocked-close", false).await;
    private_stdio_lifecycle("blocked-close", false).await;
}

#[cfg(unix)]
#[tokio::test]
async fn shared_blocked_stdout_fixture_is_cancelled_and_joined() {
    let _process_guard = support::process::process_test_guard().await;
    support::current::stdio_blocked_stdout_lifecycle().await;
    private_blocked_stdout_lifecycle().await;
}

#[cfg(unix)]
#[tokio::test]
async fn shared_drop_fixture_characterizes_cleanup_and_private_ownership() {
    let _process_guard = support::process::process_test_guard().await;
    let _current_exited = support::current::stdio_lifecycle("drop-cleanup", true).await;
    private_stdio_lifecycle("drop-cleanup", true).await;
}

#[cfg(unix)]
async fn private_stdio_lifecycle(mode: &str, drop_only: bool) {
    let directory = tempfile::tempdir().unwrap();
    let log = directory.path().join(format!("{mode}.log"));
    let (command, args) = support::process::fixture_command(mode);
    let transport =
        StdioTransport::new(command, args).with_env(support::process::lifecycle_env(&log));
    let service = stdio_service(transport);
    initialize(&service).await;
    support::process::wait_for_stage(&log, "initialized").await;
    let blocked = if mode == "blocked-close" {
        support::process::wait_for_stage(&log, "blocked-stdin").await;
        let params = document(&format!(r#"{{"data":"{}"}}"#, "x".repeat(8 * 1024 * 1024)));
        Some(
            service
                .peer()
                .request("blocked/write", Some(params))
                .await
                .unwrap(),
        )
    } else {
        None
    };
    if blocked.is_some() {
        support::process::wait_for_stage(&log, "stdin-buffered").await;
        let buffered = support::process::recorded_usize(&log, "stdin-buffered");
        assert!(buffered > 0 && buffered < 8 * 1024 * 1024);
    }
    if drop_only {
        support::process::wait_for_stage(&log, "descendant-started").await;
        drop(service);
    } else {
        let _ = service.close(Duration::from_secs(2)).await;
    }
    drop(blocked);
    support::process::wait_for_process_exit(&log).await;
    if drop_only {
        assert!(
            support::process::wait_for_descendant_exit_within(&log, Duration::from_secs(2)).await,
            "private stdio owner must terminate the descendant process tree"
        );
    }
}

#[cfg(unix)]
async fn private_blocked_stdout_lifecycle() {
    let directory = tempfile::tempdir().unwrap();
    let log = directory.path().join("blocked-stdout.log");
    let (command, args) = support::process::fixture_command("blocked-stdout");
    let transport =
        StdioTransport::new(command, args).with_env(support::process::lifecycle_env(&log));
    let (peer, channels) = McpPeer::with_capacities(Arc::new(TestHandler), 4, 4);
    let (inbound, blocked_inbound) = tokio::sync::mpsc::channel(1);
    let cancellation = tokio_util::sync::CancellationToken::new();
    let task_cancellation = cancellation.clone();
    let task =
        tokio::spawn(async move { transport.run(channels, inbound, task_cancellation).await });
    let pending = peer
        .request(
            "initialize",
            Some(document(
                r#"{"clientInfo":{"name":"m8-stdout","version":"1"}}"#,
            )),
        )
        .await
        .unwrap();
    support::process::wait_for_stage(&log, "stdout-started").await;
    tokio::time::timeout(Duration::from_secs(2), async {
        while blocked_inbound.capacity() != 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("private stdio inbound channel must fill");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        !support::process::stage_recorded(&log, "stdout-finished"),
        "private stdio fixture must still be blocked on stdout"
    );
    cancellation.cancel();
    tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    drop(pending);
    support::process::wait_for_process_exit(&log).await;
}
