//! Common INITIAL and established-common REOPEN OAuth/transient behavior over the real HTTP transport.
use super::sse_fixture::*;
use crate::peer::{McpHandlerError, McpNotification, McpPeerHandler, McpServerRequest};
use crate::service::McpService;
use crate::transport::HttpTransport;
use async_trait::async_trait;
use serde_json::{Value, json, value::RawValue};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;

const BOUND: Duration = Duration::from_secs(5);
const QUIET_WINDOW: Duration = Duration::from_millis(300);

struct ProgressClient {
    updates: mpsc::UnboundedSender<(Value, f64)>,
}

#[async_trait]
impl McpPeerHandler for ProgressClient {
    async fn handle_request(
        &self,
        _request: McpServerRequest,
    ) -> Result<Arc<RawValue>, McpHandlerError> {
        panic!("unexpected server request")
    }

    async fn handle_progress(&self, notification: McpNotification) {
        if let Some(params) = notification.params()
            && let Ok(value) = serde_json::from_str::<Value>(params.get())
            && let Some(progress) = value.get("progress").and_then(Value::as_f64)
        {
            let _ = self
                .updates
                .send((value["progressToken"].clone(), progress));
        }
    }

    async fn handle_notification(&self, _notification: McpNotification) {}
}

fn document(raw: &str) -> Arc<RawValue> {
    pi_core::json::parse_raw_value(raw.as_bytes()).unwrap()
}

struct CommonCase {
    fixture: OAuthSseFixture,
    service: McpService,
    progress: mpsc::UnboundedReceiver<(Value, f64)>,
}

impl CommonCase {
    async fn start(options: SseOptions) -> Self {
        let fixture = OAuthSseFixture::start(options).await;
        let transport =
            HttpTransport::new(fixture.url().into()).with_oauth_auth(fixture.oauth_client().await);
        let (updates, progress) = mpsc::unbounded_channel();
        let service = McpService::start(
            Arc::new(ProgressClient { updates }),
            16,
            16,
            16,
            move |channels, inbound, cancellation| transport.run(channels, inbound, cancellation),
        );
        service
            .initialize(
                document(
                    r#"{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"common-sse-test","version":"1"}}"#,
                ),
                BOUND,
            )
            .await
            .unwrap();
        Self {
            fixture,
            service,
            progress,
        }
    }

    async fn successful_open(&self, expected_successes: usize) -> usize {
        let snapshot = self
            .fixture
            .wait_for(|snapshot| {
                snapshot
                    .events
                    .iter()
                    .filter(|event| {
                        matches!(event, Event::ServerBodyStarted(ServerStream::Common { .. }))
                    })
                    .count()
                    >= expected_successes
            })
            .await;
        snapshot
            .events
            .iter()
            .filter_map(|event| match event {
                Event::ServerBodyStarted(ServerStream::Common { ordinal, .. }) => Some(*ordinal),
                _ => None,
            })
            .nth(expected_successes - 1)
            .unwrap()
    }

    async fn probe(&mut self, lane: &str, common_ordinal: Option<usize>) {
        let gate = self.fixture.hold(GatePoint::Probe(lane.into()));
        let params = document(&json!({"name":"probe","arguments":{"lane":lane}}).to_string());
        let handle = self
            .service
            .peer()
            .request("tools/call", Some(params))
            .await
            .unwrap();
        let request_id: Value = serde_json::from_str(handle.id().raw().get()).unwrap();
        gate.wait_entered().await;
        let snapshot = self.fixture.snapshot();
        let posts: Vec<_> = snapshot
            .posts
            .iter()
            .filter(|post| post.lane.as_deref() == Some(lane))
            .collect();
        assert_eq!(posts.len(), 1, "probe must not be reexecuted");
        assert!(posts[0].authorized, "server validates the actual bearer");
        assert_eq!(posts[0].progress_token.as_ref(), Some(&request_id));
        assert_eq!(posts[0].id.as_ref(), Some(&request_id));
        assert_eq!(posts[0].session.as_deref(), Some("session-1"));
        let saved = self.fixture.saved_tokens().await.unwrap();
        assert_eq!(
            posts[0].authorization,
            Some(format!("Bearer {}", saved.access))
        );
        if let Some(ordinal) = common_ordinal {
            self.fixture
                .emit_common_progress(ordinal, request_id.clone(), 777)
                .await;
            tokio::time::timeout(BOUND, async {
                loop {
                    let (token, progress) = self
                        .progress
                        .recv()
                        .await
                        .expect("progress receiver closed");
                    if token == request_id {
                        assert_eq!(progress, 777.0);
                        break;
                    }
                }
            })
            .await
            .expect("peer must consume actual common progress for the pending probe");
        }
        gate.release();
        let result = handle.wait_with_timeout(BOUND).await.unwrap();
        let result: Value = serde_json::from_str(result.get()).unwrap();
        assert_eq!(result["content"][0]["text"], format!("probe:{lane}"));
        assert_eq!(result["isError"], false);
    }

    async fn establish_then_end_common(&mut self) {
        let ordinal = self.successful_open(1).await;
        assert_eq!(
            ordinal, 1,
            "this phase starts with an unchallenged common GET"
        );
        self.probe("before-common-eof", Some(ordinal)).await;
        self.fixture.gate(GatePoint::CommonEof(ordinal)).release();
    }

    async fn close(self) -> OAuthSseFixture {
        self.service
            .close(Duration::from_secs(2))
            .await
            .expect("transport cleanup failed");
        self.fixture
    }
}

#[derive(Clone, Copy)]
struct FailedOpening {
    wire_start: usize,
    wire_end: usize,
    exchange_end: usize,
}

fn rejection_bounds(reply: ResumeReply) -> (u16, usize, usize) {
    match reply {
        ResumeReply::Unauthorized => (401, 2, 1),
        ResumeReply::InsufficientScope | ResumeReply::Forbidden => (403, 1, 0),
        _ => panic!("not a terminal common GET script"),
    }
}

fn assert_common_only(snapshot: &Snapshot) {
    assert_eq!(snapshot.initializations, 1);
    assert!(
        snapshot.executions.is_empty(),
        "no echo RPC exists in these common-only cases"
    );
    assert!(snapshot.cancellations.is_empty());
    assert!(
        snapshot
            .posts
            .iter()
            .all(|post| post.method != "tools/call" || post.body["params"]["name"] == "probe")
    );
    assert!(
        snapshot
            .gets
            .iter()
            .all(|get| matches!(get.kind, GetKind::CommonInitial | GetKind::CommonReopen)),
        "including rejected/unclassified wire GETs in the ledger"
    );
    for get in &snapshot.gets {
        assert_eq!(get.session.as_deref(), Some("session-1"));
        assert_eq!(
            get.cursor.as_deref(),
            if get.kind == GetKind::CommonInitial {
                None
            } else {
                Some("common/session-1/1")
            }
        );
    }
}

fn assert_local_bound(
    snapshot: &Snapshot,
    failure: FailedOpening,
    reopened: bool,
    reply: ResumeReply,
) {
    let (status, attempts, exchanges) = rejection_bounds(reply);
    assert_eq!(failure.wire_start, usize::from(reopened));
    assert_eq!(failure.wire_end - failure.wire_start, attempts);
    assert_eq!(failure.exchange_end, exchanges);
    for (attempt, get) in snapshot.gets[failure.wire_start..failure.wire_end]
        .iter()
        .enumerate()
    {
        assert_eq!(
            get.kind,
            if reopened {
                GetKind::CommonReopen
            } else {
                GetKind::CommonInitial
            }
        );
        assert_eq!(get.planned_status, status);
        assert_eq!(get.session.as_deref(), Some("session-1"));
        assert_eq!(
            get.cursor.as_deref(),
            if reopened {
                Some("common/session-1/1")
            } else {
                None
            }
        );
        assert_eq!(
            get.authorization.as_deref(),
            Some(if attempt == 0 {
                "Bearer initial"
            } else {
                "Bearer access-1"
            })
        );
    }
    if exchanges == 1 {
        let exchange = &snapshot.exchanges[0];
        assert_eq!(exchange.grant, "refresh-0");
        assert_eq!(exchange.issued_access.as_deref(), Some("access-1"));
        assert_eq!(exchange.issued_refresh.as_deref(), Some("refresh-1"));
        assert!(exchange.response_prepared);
        assert!(!exchange.handler_dropped);
    }
}

async fn terminal_case(reopened: bool, reply: ResumeReply) -> (CommonCase, FailedOpening) {
    let mut case = CommonCase::start(SseOptions {
        post_unauthorized_once: false,
        common_initial_reply: if reopened {
            ResumeReply::Success
        } else {
            reply
        },
        common_reopen_reply: if reopened {
            reply
        } else {
            ResumeReply::Success
        },
        ..Default::default()
    })
    .await;
    if reopened {
        case.establish_then_end_common().await;
    }
    let (_, attempts, exchanges) = rejection_bounds(reply);
    let wire_start = usize::from(reopened);
    let wire_end = wire_start + attempts;
    let snapshot = case
        .fixture
        .wait_for(|snapshot| {
            snapshot.gets.len() >= wire_end && snapshot.exchanges.len() >= exchanges
        })
        .await;
    let failure = FailedOpening {
        wire_start,
        wire_end,
        exchange_end: exchanges,
    };
    assert_local_bound(&snapshot, failure, reopened, reply);
    (case, failure)
}

async fn oracle_terminal(reopened: bool, reply: ResumeReply) {
    let (mut case, failure) = terminal_case(reopened, reply).await;
    case.probe("alive-after-common-failure", None).await;
    let extra = case
        .fixture
        .wait_for_with_timeout(QUIET_WINDOW, |snapshot| {
            snapshot.gets.len() > failure.wire_end
        })
        .await;
    assert!(
        extra.is_err(),
        "terminal common GET failure must not begin another wire attempt"
    );
    let snapshot = case.fixture.snapshot();
    assert_common_only(&snapshot);
    assert_eq!(snapshot.gets.len(), failure.wire_end);
    assert_eq!(snapshot.exchanges.len(), failure.exchange_end);
    let expected_refreshes = rejection_bounds(reply).2;
    assert_eq!(
        case.fixture.saved_tokens().await.unwrap(),
        SavedTokens {
            access: if expected_refreshes == 1 {
                "access-1".into()
            } else {
                "initial".into()
            },
            refresh: Some(format!("refresh-{expected_refreshes}")),
        }
    );
    let fixture = case.close().await;
    let final_snapshot = fixture.snapshot();
    assert_common_only(&final_snapshot);
    assert_eq!(final_snapshot.gets.len(), failure.wire_end);
    assert_eq!(final_snapshot.exchanges.len(), failure.exchange_end);
}

#[tokio::test]
async fn local_bound_common_initial_and_reopened_rejections_have_separate_method_intervals() {
    for reopened in [false, true] {
        for reply in [
            ResumeReply::Unauthorized,
            ResumeReply::InsufficientScope,
            ResumeReply::Forbidden,
        ] {
            let (case, failure) = terminal_case(reopened, reply).await;
            let fixture = case.close().await;
            assert_local_bound(&fixture.snapshot(), failure, reopened, reply);
        }
    }
}

#[tokio::test]
async fn oracle_desired_common_initial_exhausted_401_does_not_open_again() {
    oracle_terminal(false, ResumeReply::Unauthorized).await;
}
#[tokio::test]
async fn oracle_desired_common_initial_scope_403_does_not_open_again() {
    oracle_terminal(false, ResumeReply::InsufficientScope).await;
}
#[tokio::test]
async fn oracle_desired_common_initial_plain_403_does_not_open_again() {
    oracle_terminal(false, ResumeReply::Forbidden).await;
}
#[tokio::test]
async fn oracle_desired_common_reopened_exhausted_401_does_not_open_again() {
    oracle_terminal(true, ResumeReply::Unauthorized).await;
}
#[tokio::test]
async fn oracle_desired_common_reopened_scope_403_does_not_open_again() {
    oracle_terminal(true, ResumeReply::InsufficientScope).await;
}
#[tokio::test]
async fn oracle_desired_common_reopened_plain_403_does_not_open_again() {
    oracle_terminal(true, ResumeReply::Forbidden).await;
}

async fn oracle_transient(reopened: bool) {
    let mut case = CommonCase::start(SseOptions {
        post_unauthorized_once: false,
        common_initial_reply: if reopened {
            ResumeReply::Success
        } else {
            ResumeReply::TransientThenSuccess
        },
        common_reopen_reply: if reopened {
            ResumeReply::TransientThenSuccess
        } else {
            ResumeReply::Success
        },
        ..Default::default()
    })
    .await;
    if reopened {
        case.establish_then_end_common().await;
    }
    let expected_gets = if reopened { 3 } else { 2 };
    let ordinal = case.successful_open(if reopened { 2 } else { 1 }).await;
    assert_eq!(ordinal, expected_gets);
    case.probe("after-common-transient", Some(ordinal)).await;
    let snapshot = case.fixture.snapshot();
    assert_common_only(&snapshot);
    assert_eq!(snapshot.gets.len(), expected_gets);
    let expected_kinds = if reopened {
        vec![
            GetKind::CommonInitial,
            GetKind::CommonReopen,
            GetKind::CommonReopen,
        ]
    } else {
        vec![GetKind::CommonInitial, GetKind::CommonInitial]
    };
    assert_eq!(
        snapshot.gets.iter().map(|get| get.kind).collect::<Vec<_>>(),
        expected_kinds
    );
    assert!(
        snapshot
            .gets
            .iter()
            .all(|get| get.authorization.as_deref() == Some("Bearer initial"))
    );
    assert_eq!(snapshot.gets[usize::from(reopened)].planned_status, 503);
    assert!(snapshot.exchanges.is_empty());
    assert_eq!(
        case.fixture.saved_tokens().await.unwrap(),
        SavedTokens {
            access: "initial".into(),
            refresh: Some("refresh-0".into()),
        }
    );
    let fixture = case.close().await;
    let final_snapshot = fixture.snapshot();
    assert_common_only(&final_snapshot);
    assert_eq!(final_snapshot.gets.len(), expected_gets);
    assert!(final_snapshot.exchanges.is_empty());
}

#[tokio::test]
async fn oracle_desired_common_initial_503_retries_and_becomes_usable() {
    oracle_transient(false).await;
}
#[tokio::test]
async fn oracle_desired_common_reopened_503_retries_and_becomes_usable() {
    oracle_transient(true).await;
}
