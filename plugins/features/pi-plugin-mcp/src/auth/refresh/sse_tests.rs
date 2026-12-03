//! OAuth SSE response-stream recovery over the real private HTTP transport and peer.
use super::sse_fixture::*;
use super::*;
use crate::client::operation::{ConnectionMode, DispatchGate, OperationGuard, RequestControl};
use crate::peer::{
    McpHandlerError, McpNotification, McpPeerHandler, McpRequestHandle, McpServerRequest,
};
use crate::service::McpService;
use crate::transport::HttpTransport;
use serde_json::{Value, value::RawValue};
use std::time::Duration;

struct NoopHandler;

#[async_trait]
impl McpPeerHandler for NoopHandler {
    async fn handle_request(
        &self,
        _request: McpServerRequest,
    ) -> Result<Arc<RawValue>, McpHandlerError> {
        panic!("unexpected server request")
    }

    async fn handle_progress(&self, _notification: McpNotification) {}

    async fn handle_notification(&self, _notification: McpNotification) {}
}

fn document(raw: &str) -> Arc<RawValue> {
    pi_core::json::parse_raw_value(raw.as_bytes()).unwrap()
}

async fn connect(f: &OAuthSseFixture) -> McpService {
    let transport = HttpTransport::new(f.url().into()).with_oauth_auth(f.oauth_client().await);
    let service = McpService::start(
        Arc::new(NoopHandler),
        16,
        16,
        16,
        move |channels, inbound, cancellation| transport.run(channels, inbound, cancellation),
    );
    service
        .initialize(
            document(
                r#"{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"sse-test","version":"1"}}"#,
            ),
            Duration::from_secs(5),
        )
        .await
        .unwrap();
    // No application request exists yet: wait for the initial common stream to open on the server.
    f.wait_for(|snapshot| {
        snapshot
            .events
            .iter()
            .any(|event| matches!(event, Event::ServerBodyStarted(ServerStream::Common { .. })))
    })
    .await;
    assert_eq!(f.snapshot().gets.len(), 1);
    assert_eq!(f.snapshot().gets[0].kind, GetKind::CommonInitial);
    service
}

async fn send_echo(
    service: &McpService,
    mode: ConnectionMode,
) -> (
    OperationGuard,
    Arc<DispatchGate>,
    RequestControl,
    McpRequestHandle,
) {
    let guard = OperationGuard::new(pi_core::AbortHandle::new().1, None);
    let gate = Arc::new(DispatchGate::default());
    let control = RequestControl::new(guard.operation(), &gate);
    let params = Some(document(r#"{"name":"echo","arguments":{"lane":"main"}}"#));
    let handle = match mode {
        ConnectionMode::Supervised => service
            .peer()
            .request_with_recovery("tools/call", params, control.recovery_budget())
            .await
            .unwrap(),
        ConnectionMode::Explicit => service.peer().request("tools/call", params).await.unwrap(),
    };
    (guard, gate, control, handle)
}

fn assert_echo_and_common(snapshot: &Snapshot) {
    let posts: Vec<_> = snapshot
        .posts
        .iter()
        .filter(|post| post.method == "tools/call" && post.body["params"]["name"] == "echo")
        .collect();
    assert_eq!(
        posts.len(),
        2,
        "GET resumption must never reexecute the echo POST"
    );
    assert_eq!(posts[0].id, posts[1].id);
    assert_eq!(
        posts[0].body, posts[1].body,
        "including genuine progress metadata"
    );
    assert_eq!(posts[0].session, posts[1].session);
    assert!(
        !snapshot
            .gets
            .iter()
            .any(|get| get.kind == GetKind::Rejected),
        "unexpected MCP GET was dispatched"
    );
    assert_eq!(snapshot.executions, ["main"]);
    assert_eq!(snapshot.initializations, 1);
    assert_eq!(
        snapshot
            .gets
            .iter()
            .filter(|get| get.kind == GetKind::CommonInitial)
            .count(),
        1
    );
    assert_eq!(
        snapshot
            .gets
            .iter()
            .filter(|get| get.kind == GetKind::CommonReopen)
            .count(),
        0
    );
    assert_eq!(
        snapshot.max_exchange_overlap, 1,
        "isolated, sequential refresh precondition"
    );
}

#[tokio::test]
async fn local_bound_real_sdk_post_and_resumed_get_recover_independently() {
    for mode in [ConnectionMode::Explicit, ConnectionMode::Supervised] {
        for unchanged_access_token in [false, true] {
            let f = OAuthSseFixture::start(SseOptions {
                unchanged_access_token,
                ..Default::default()
            })
            .await;
            let service = connect(&f).await;
            let (_guard, _gate, control, handle) = send_echo(&service, mode).await;
            let rpc_id: Value = serde_json::from_str(handle.id().raw().get()).unwrap();
            let result = handle
                .wait_with_timeout(Duration::from_secs(5))
                .await
                .unwrap();
            let result_json: Value = serde_json::from_str(result.get()).unwrap();
            assert_eq!(result_json["content"][0]["text"], "echo:main");
            if mode == ConnectionMode::Supervised {
                assert!(!control.try_recover().unwrap());
            }
            let snapshot = f.snapshot();
            assert_echo_and_common(&snapshot);
            let gets: Vec<_> = snapshot
                .gets
                .iter()
                .filter(|get| get.kind == GetKind::Response)
                .collect();
            assert_eq!(gets.len(), 2);
            assert_eq!(gets[0].cursor, gets[1].cursor);
            assert_eq!(gets[0].session, gets[1].session);
            assert_eq!(gets[0].session.as_deref(), Some("session-1"));
            assert_eq!(
                gets[0].authorization.as_deref(),
                Some(if unchanged_access_token {
                    "Bearer initial"
                } else {
                    "Bearer access-1"
                })
            );
            assert_eq!(
                gets[1].authorization.as_deref(),
                Some(if unchanged_access_token {
                    "Bearer initial"
                } else {
                    "Bearer access-2"
                })
            );
            assert_eq!(
                snapshot
                    .posts
                    .iter()
                    .find(|post| post.lane.as_deref() == Some("main"))
                    .unwrap()
                    .id
                    .as_ref(),
                Some(&rpc_id)
            );
            assert_eq!(snapshot.exchanges.len(), 2);
            assert_eq!(snapshot.exchanges[0].grant, "refresh-0");
            assert_eq!(snapshot.exchanges[1].grant, "refresh-1");
            assert_eq!(
                f.saved_tokens().await.unwrap(),
                SavedTokens {
                    access: if unchanged_access_token {
                        "initial".into()
                    } else {
                        "access-2".into()
                    },
                    refresh: Some("refresh-2".into()),
                }
            );
            assert!(!snapshot.events.iter().any(|event| matches!(
                event,
                Event::ServerBodyDropped {
                    stream: ServerStream::Common { .. },
                    ..
                }
            )));
            service.close(Duration::from_secs(2)).await.unwrap();
            assert_echo_and_common(&f.snapshot());
        }
    }
}

#[tokio::test]
async fn local_bound_failed_get_invocation_stops_its_own_auth_reaction_only() {
    for (resume_reply, status, attempts, resume_exchanges) in [
        (ResumeReply::Unauthorized, 401, 2, 1),
        (ResumeReply::InsufficientScope, 403, 1, 0),
        (ResumeReply::Forbidden, 403, 1, 0),
    ] {
        let f = OAuthSseFixture::start(SseOptions {
            resume_reply,
            ..Default::default()
        })
        .await;
        let service = connect(&f).await;
        let (_guard, _gate, control, handle) =
            send_echo(&service, ConnectionMode::Supervised).await;
        assert!(
            handle
                .wait_with_timeout(Duration::from_secs(5))
                .await
                .is_err(),
            "terminal resumed GET failure must fail the pending request promptly"
        );
        let snapshot = f.snapshot();
        let response_gets: Vec<_> = snapshot
            .gets
            .iter()
            .filter(|get| get.kind == GetKind::Response)
            .collect();
        assert_eq!(response_gets.len(), attempts);
        assert!(response_gets.iter().all(|get| get.planned_status == status));
        assert_echo_and_common(&snapshot);
        assert_eq!(snapshot.exchanges.len(), 1 + resume_exchanges);
        assert!(!control.try_recover().unwrap());
        service.close(Duration::from_secs(2)).await.unwrap();
        assert_echo_and_common(&f.snapshot());
    }
}

#[tokio::test]
async fn local_bound_transient_get_allows_another_open_without_reexecuting_echo() {
    let f = OAuthSseFixture::start(SseOptions {
        resume_reply: ResumeReply::TransientThenSuccess,
        ..Default::default()
    })
    .await;
    let service = connect(&f).await;
    let (_guard, _gate, control, handle) = send_echo(&service, ConnectionMode::Supervised).await;
    let result = handle
        .wait_with_timeout(Duration::from_secs(5))
        .await
        .unwrap();
    let result_json: Value = serde_json::from_str(result.get()).unwrap();
    assert_eq!(result_json["content"][0]["text"], "echo:main");
    let snapshot = f.snapshot();
    assert_echo_and_common(&snapshot);
    let response_gets: Vec<_> = snapshot
        .gets
        .iter()
        .filter(|get| get.kind == GetKind::Response)
        .collect();
    assert_eq!(response_gets.len(), 2);
    assert_eq!(response_gets[0].planned_status, 503);
    assert_eq!(
        snapshot.exchanges.len(),
        1,
        "503 is not an auth replay; only the original POST refreshed"
    );
    assert!(!control.try_recover().unwrap());
    service.close(Duration::from_secs(2)).await.unwrap();
    assert_echo_and_common(&f.snapshot());
}
