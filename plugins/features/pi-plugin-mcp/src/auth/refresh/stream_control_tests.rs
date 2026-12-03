//! GET auth waits keep request authority without borrowing the POST's recovery allowance.
use super::sse_fixture::{OAuthSseFixture, ResumeReply, SseOptions};
use super::*;
use crate::client::operation::{DispatchGate, OperationError, OperationGuard, RequestControl};
use crate::http_client::{
    BytePostRequest, ByteStreamRequest, HttpBackendError, RawHttpClient, RawHttpError,
    RawHttpStream, RawPostResponse,
};
use crate::transport::{HttpAuth, OAuthAuth};
use serde_json::json;
use std::collections::HashMap;
use std::time::Duration;

#[allow(dead_code)]
#[derive(Debug)]
enum StreamTestError {
    Control(OperationError),
    Peer(crate::peer::McpPeerError),
    Raw(RawHttpError),
}

async fn initialize(fixture: &OAuthSseFixture) -> OAuthAuth {
    let auth = OAuthAuth::new(fixture.oauth_client().await);
    let raw = RawHttpClient::new();
    let opening = auth.acquire().await.unwrap();
    let body = Arc::from(
        serde_json::to_vec(&json!({
            "jsonrpc":"2.0","id":0,"method":"initialize",
            "params":{"protocolVersion":"2025-03-26","capabilities":{},
                "clientInfo":{"name":"get-fence-test","version":"1"}}
        }))
        .unwrap(),
    );
    let response = raw
        .post(BytePostRequest {
            uri: fixture.url().into(),
            body,
            session: None,
            token: opening.token().cloned(),
            headers: HashMap::new(),
            max_event_bytes: 16 * 1024 * 1024,
            requires_reply: true,
            discover_unattached: false,
            metadata_observer: None,
        })
        .await
        .unwrap();
    assert!(
        matches!(response, RawPostResponse::Json(_, metadata) if metadata.session.as_deref() == Some("session-1"))
    );
    auth
}

async fn open_controlled_stream(
    auth: &OAuthAuth,
    uri: Arc<str>,
    control: &RequestControl,
) -> Result<RawHttpStream, StreamTestError> {
    control.check_dispatch().map_err(StreamTestError::Control)?;
    let opening = auth.acquire().await.map_err(StreamTestError::Peer)?;
    control.check_dispatch().map_err(StreamTestError::Control)?;
    let send = |token: Option<String>| {
        let uri = uri.clone();
        async move {
            RawHttpClient::new()
                .open_stream(ByteStreamRequest {
                    uri,
                    session: Some("session-1".into()),
                    cursor: None,
                    token,
                    headers: HashMap::new(),
                    max_event_bytes: 16 * 1024 * 1024,
                    metadata_observer: None,
                })
                .await
        }
    };
    match send(opening.token().cloned()).await {
        Ok(response) => Ok(response.body),
        Err(RawHttpError::Backend(
            error @ HttpBackendError::Authentication {
                insufficient_scope: false,
                ..
            },
        )) => {
            control.check_dispatch().map_err(StreamTestError::Control)?;
            let recovered = auth.react(&opening).await.map_err(StreamTestError::Peer)?;
            control.check_dispatch().map_err(StreamTestError::Control)?;
            if !recovered {
                return Err(StreamTestError::Raw(RawHttpError::Backend(error)));
            }
            let refreshed = auth.acquire().await.map_err(StreamTestError::Peer)?;
            control.check_dispatch().map_err(StreamTestError::Control)?;
            send(refreshed.token().cloned())
                .await
                .map(|response| response.body)
                .map_err(StreamTestError::Raw)
        }
        Err(error) => Err(StreamTestError::Raw(error)),
    }
}

#[tokio::test]
async fn get_refresh_wait_rechecks_cancelled_retired_and_superseded_authority() {
    for invalidation in 0..3 {
        let fixture = OAuthSseFixture::start(SseOptions {
            common_initial_reply: ResumeReply::AuthenticateThenSuccess,
            ..Default::default()
        })
        .await;
        let auth = Arc::new(initialize(&fixture).await);
        let (abort, signal) = pi_core::AbortHandle::new();
        let guard = OperationGuard::new(signal, None);
        let gate = Arc::new(DispatchGate::default());
        let control = RequestControl::new(guard.operation(), &gate);
        assert!(
            control.try_recover().unwrap(),
            "the POST already spent its allowance"
        );
        let exchange = fixture.hold_exchange(1);
        let uri: Arc<str> = fixture.url().into();
        let task = tokio::spawn({
            let auth = auth.clone();
            let control = control.clone();
            async move { open_controlled_stream(&auth, uri, &control).await }
        });
        exchange.wait_entered().await;
        match invalidation {
            0 => abort.abort(),
            1 => gate.retire(),
            _ => gate.supersede(),
        }
        exchange.release();
        let error = match tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap()
        {
            Err(error) => error,
            Ok(_) => panic!("retired GET replay reached the server"),
        };
        let expected = match invalidation {
            0 => OperationError::Cancelled,
            1 => OperationError::AuthorityRetired,
            _ => OperationError::TransportSuperseded,
        };
        assert!(matches!(error, StreamTestError::Control(actual) if actual == expected));
        let snapshot = fixture.snapshot();
        assert_eq!(snapshot.gets.len(), 1, "no GET after the held exchange");
        assert_eq!(
            snapshot.exchanges.len(),
            1,
            "rotation is not cancelled with its waiter"
        );
        assert_eq!(
            fixture.saved_tokens().await.unwrap().refresh.as_deref(),
            Some("refresh-1")
        );
    }
}

#[tokio::test]
async fn get_recovery_remains_local_after_the_application_allowance_is_spent() {
    let fixture = OAuthSseFixture::start(SseOptions {
        common_initial_reply: ResumeReply::AuthenticateThenSuccess,
        ..Default::default()
    })
    .await;
    let auth = initialize(&fixture).await;
    let guard = OperationGuard::new(pi_core::AbortHandle::new().1, None);
    let gate = Arc::new(DispatchGate::default());
    let control = RequestControl::new(guard.operation(), &gate);
    assert!(control.try_recover().unwrap());
    let body = open_controlled_stream(&auth, fixture.url().into(), &control)
        .await
        .unwrap();
    assert!(!control.try_recover().unwrap());
    assert_eq!(fixture.snapshot().gets.len(), 2);
    assert_eq!(fixture.snapshot().exchanges.len(), 1);
    drop(body);
}
