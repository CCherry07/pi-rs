use serde_json::value::RawValue;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use futures::FutureExt;
use futures::future::{BoxFuture, Shared};
use tokio::sync::mpsc;
use tokio::task::AbortHandle;
use tokio_util::sync::CancellationToken;

use crate::discovery::{DiscoveryRequest, DiscoveryResult};
use crate::peer::{McpPeer, McpPeerChannels, McpPeerError, McpPeerHandler};
use crate::transport::{InboundAdmission, McpTransportIncoming};

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub(crate) enum McpServiceError {
    #[error(transparent)]
    Peer(#[from] McpPeerError),
    #[error("MCP service shutdown timed out")]
    ShutdownTimeout,
    #[error("MCP service task failed: {0}")]
    Join(String),
}

/// Owns one private Pi MCP peer and the task driving its transport and inbound dispatch.
pub(crate) struct McpService {
    peer: Arc<McpPeer>,
    cancellation: CancellationToken,
    abort: AbortHandle,
    completion: SharedCompletion,
    shutdown_timeout: Arc<AtomicBool>,
}

type SharedCompletion = Shared<BoxFuture<'static, Result<(), McpServiceError>>>;

impl McpService {
    pub(crate) fn start<F, Fut>(
        handler: Arc<dyn McpPeerHandler>,
        control_capacity: usize,
        data_capacity: usize,
        inbound_capacity: usize,
        driver: F,
    ) -> Self
    where
        F: FnOnce(McpPeerChannels, mpsc::Sender<McpTransportIncoming>, CancellationToken) -> Fut
            + Send
            + 'static,
        Fut: Future<Output = Result<(), McpPeerError>> + Send + 'static,
    {
        assert!(
            inbound_capacity > 0,
            "MCP inbound capacity must be non-zero"
        );
        let (peer, channels) = McpPeer::with_capacities(handler, control_capacity, data_capacity);
        let (inbound_tx, mut inbound_rx) = mpsc::channel(inbound_capacity);
        let cancellation = peer.cancellation();
        let task_cancellation = cancellation.clone();
        let task_peer = peer.clone();
        let task = tokio::spawn(async move {
            let mut transport = Box::pin(driver(channels, inbound_tx, task_cancellation.clone()));
            let mut dispatch_error = None;
            let mut observed_cancellation = false;
            let mut inbound_open = true;
            let transport_result = loop {
                tokio::select! {
                    biased;
                    result = &mut transport => break result,
                    incoming = inbound_rx.recv(), if inbound_open => {
                        match incoming {
                            Some(incoming) => {
                                if let Err(error) = admit_incoming(&task_peer, incoming).await
                                    && dispatch_error.is_none()
                                {
                                    dispatch_error = Some(error);
                                    task_cancellation.cancel();
                                }
                            }
                            None => inbound_open = false,
                        }
                    }
                    () = task_cancellation.cancelled(), if !observed_cancellation => {
                        observed_cancellation = true;
                    }
                }
            };

            inbound_rx.close();
            while let Some(incoming) = inbound_rx.recv().await {
                if let Err(error) = admit_incoming(&task_peer, incoming).await
                    && dispatch_error.is_none()
                {
                    dispatch_error = Some(error);
                    task_cancellation.cancel();
                }
            }

            let transport_error = transport_result.err();
            let authoritative = match transport_error {
                Some(error)
                    if !matches!(error, McpPeerError::Cancelled(_))
                        || !task_cancellation.is_cancelled() =>
                {
                    Some(error)
                }
                _ => dispatch_error,
            };
            if let Some(error) = authoritative {
                task_peer.fail(error.clone()).await;
                Err(McpServiceError::Peer(error))
            } else {
                let terminal = if task_cancellation.is_cancelled() || observed_cancellation {
                    McpPeerError::Cancelled(None)
                } else {
                    McpPeerError::TransportClosed
                };
                task_peer.fail(terminal).await;
                Ok(())
            }
        });
        let abort = task.abort_handle();
        let shutdown_timeout = Arc::new(AtomicBool::new(false));
        let completion_peer = peer.clone();
        let completion_timeout = shutdown_timeout.clone();
        let completion = async move {
            match task.await {
                Ok(result) => result,
                Err(_) if completion_timeout.load(Ordering::Acquire) => {
                    Err(McpServiceError::ShutdownTimeout)
                }
                Err(error) => {
                    completion_peer
                        .fail(McpPeerError::Transport(format!(
                            "service task failed: {error}"
                        )))
                        .await;
                    Err(McpServiceError::Join(error.to_string()))
                }
            }
        }
        .boxed()
        .shared();

        Self {
            peer,
            cancellation,
            abort,
            completion,
            shutdown_timeout,
        }
    }

    pub(crate) fn peer(&self) -> &Arc<McpPeer> {
        &self.peer
    }

    #[cfg(test)]
    pub(crate) fn is_closed(&self) -> bool {
        self.completion.peek().is_some() || self.peer.is_closed()
    }

    pub(crate) async fn initialize(
        &self,
        params: Arc<RawValue>,
        timeout: Duration,
    ) -> Result<Arc<RawValue>, McpPeerError> {
        let result = self
            .peer
            .request("initialize", Some(params))
            .await?
            .wait_with_timeout_without_cancellation(timeout)
            .await?;
        crate::discovery::DiscoveryResult::from_initialize(result.clone())
            .map_err(|error| McpPeerError::Protocol(error.to_string()))?;
        self.peer
            .notify(concat!("notifications/", "initialized"), None)
            .await?;
        Ok(result)
    }

    pub(crate) async fn discover(
        &self,
        request: DiscoveryRequest,
        timeout: Duration,
    ) -> Result<DiscoveryResult, McpPeerError> {
        let result = self
            .peer
            .request_without_progress("server/discover", Some(request.params().clone()))
            .await?
            .wait_with_timeout(timeout)
            .await?;
        let result = DiscoveryResult::decode(result).map_err(|error| match error {
            crate::discovery::DiscoveryError::UnrecognizedResponse => {
                McpPeerError::DiscoveryUnsupported
            }
            error => McpPeerError::Protocol(error.to_string()),
        })?;
        self.peer.set_request_meta(request.meta().clone());
        Ok(result)
    }

    #[cfg(test)]
    pub(crate) async fn wait(&self) -> Result<(), McpServiceError> {
        self.completion.clone().await
    }

    pub(crate) async fn close(&self, timeout: Duration) -> Result<(), McpServiceError> {
        self.peer.retire();
        self.cancellation.cancel();
        match tokio::time::timeout(timeout, self.completion.clone()).await {
            Ok(result) => result,
            Err(_) if self.abort.is_finished() => self.completion.clone().await,
            Err(_) => {
                self.shutdown_timeout.store(true, Ordering::Release);
                let error = McpPeerError::Transport("shutdown timed out".to_owned());
                self.peer.fail(error).await;
                self.abort.abort();
                self.completion.clone().await
            }
        }
    }
}

async fn admit_incoming(
    peer: &Arc<McpPeer>,
    incoming: McpTransportIncoming,
) -> Result<(), McpPeerError> {
    let (message, associated_request, authority, admission, origin) = match incoming {
        McpTransportIncoming::Message {
            message,
            associated_request,
            authority,
            admission,
            origin,
        } => (message, associated_request, authority, admission, origin),
        McpTransportIncoming::RequestFailure { request, error } => {
            peer.fail_request(&request, error);
            return Ok(());
        }
    };
    if authority
        .as_ref()
        .is_some_and(CancellationToken::is_cancelled)
    {
        if let Some(admission) = admission {
            let _ = admission.send(Ok(InboundAdmission::Dropped));
        }
        return Ok(());
    }
    match peer
        .route_transport(message, associated_request, origin)
        .await
    {
        Ok(routed) => {
            if let Some(admission) = admission {
                let _ = admission.send(Ok(routed.disposition()));
            }
            routed.finish();
            Ok(())
        }
        Err(error) => {
            if let Some(admission) = admission {
                let _ = admission.send(Err(error.clone()));
            }
            Err(error)
        }
    }
}

impl Drop for McpService {
    fn drop(&mut self) {
        self.peer.retire();
        self.cancellation.cancel();
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroUsize;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use super::*;
    use crate::peer::{
        McpHandlerError, McpNotification, McpOutbound, McpPeerError, McpPeerHandler,
        McpServerRequest,
    };
    use crate::protocol::{McpIncoming, McpProtocolCodec};
    use crate::subscription::McpSubscriptionFilter;
    use async_trait::async_trait;

    fn document(raw: &str) -> Arc<RawValue> {
        pi_core::json::parse_raw_value(raw.as_bytes()).unwrap()
    }

    fn incoming(raw: String) -> McpIncoming {
        McpProtocolCodec::standard()
            .decode(raw.into_bytes())
            .unwrap()
    }

    #[derive(Default)]
    struct Handler;

    #[async_trait]
    impl McpPeerHandler for Handler {
        async fn handle_request(
            &self,
            _request: McpServerRequest,
        ) -> Result<Arc<RawValue>, McpHandlerError> {
            panic!("unexpected request")
        }

        async fn handle_progress(&self, _notification: McpNotification) {}

        async fn handle_notification(&self, _notification: McpNotification) {}
    }

    #[tokio::test]
    async fn initialization_notification_and_discovery_preserve_wire_order() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let service = McpService::start(Arc::new(Handler), 8, 8, 8, {
            let seen = seen.clone();
            move |mut channels, inbound, cancellation| async move {
                while let Some(outbound) = channels.data_rx.recv().await {
                    match outbound {
                        McpOutbound::Request { id, method, .. } => {
                            seen.lock().unwrap().push(method.clone());
                            let result = if method == "initialize" {
                                r#"{"protocolVersion":"2025-11-25","capabilities":{},"serverInfo":{"name":"fixture","version":"1"}}"#
                            } else {
                                r#"{"resultType":"complete","supportedVersions":["2026-07-28"],"capabilities":{}}"#
                            };
                            inbound
                                .send(
                                    incoming(format!(
                                        r#"{{"jsonrpc":"2.0","id":{},"result":{result}}}"#,
                                        std::str::from_utf8(id.as_bytes()).unwrap()
                                    ))
                                    .into(),
                                )
                                .await
                                .unwrap();
                        }
                        McpOutbound::Notification { method, .. } => {
                            seen.lock().unwrap().push(method);
                        }
                        _ => {}
                    }
                    if seen.lock().unwrap().len() == 3 {
                        break;
                    }
                }
                cancellation.cancelled().await;
                Ok(())
            }
        });

        let initialized = service
            .initialize(
                document(r#"{"clientInfo":{"name":"pi","version":"1"}}"#),
                Duration::from_secs(1),
            )
            .await
            .unwrap();
        assert!(
            std::str::from_utf8(initialized.get().as_bytes())
                .unwrap()
                .contains("protocolVersion")
        );
        let discovered = service
            .discover(
                crate::discovery::DiscoveryRequest::new(),
                Duration::from_secs(1),
            )
            .await
            .unwrap();
        assert!(
            std::str::from_utf8(discovered.raw().get().as_bytes())
                .unwrap()
                .contains("supportedVersions")
        );
        assert_eq!(
            seen.lock().unwrap().as_slice(),
            ["initialize", "notifications/initialized", "server/discover"]
        );
        service.close(Duration::from_secs(1)).await.unwrap();
    }

    #[tokio::test]
    async fn invalid_initialize_result_does_not_publish_initialized() {
        let (seen_tx, mut seen_rx) = tokio::sync::mpsc::unbounded_channel();
        let service = McpService::start(
            Arc::new(Handler),
            4,
            4,
            4,
            move |mut channels, inbound, cancellation| async move {
                while let Some(outbound) = channels.data_rx.recv().await {
                    match outbound {
                        McpOutbound::Request { id, method, .. } => {
                            seen_tx.send(method).unwrap();
                            inbound
                                .send(
                                    incoming(format!(
                                        r#"{{"jsonrpc":"2.0","id":{},"result":{{"protocolVersion":"future","capabilities":{{}},"serverInfo":{{"name":"fixture","version":"1"}}}}}}"#,
                                        std::str::from_utf8(id.as_bytes()).unwrap()
                                    ))
                                    .into(),
                                )
                                .await
                                .unwrap();
                        }
                        McpOutbound::Notification { method, .. } => {
                            seen_tx.send(method).unwrap();
                        }
                        _ => {}
                    }
                }
                cancellation.cancelled().await;
                Ok(())
            },
        );

        assert!(matches!(
            service
                .initialize(
                    document(r#"{"protocolVersion":"2025-11-25"}"#),
                    Duration::from_secs(1),
                )
                .await,
            Err(McpPeerError::Protocol(_))
        ));
        assert_eq!(seen_rx.recv().await.as_deref(), Some("initialize"));
        assert!(
            tokio::time::timeout(Duration::from_millis(20), seen_rx.recv())
                .await
                .is_err(),
            "invalid initialization must not publish notifications/initialized"
        );
        let _ = service.close(Duration::from_secs(1)).await;
    }

    #[tokio::test]
    async fn initialize_timeout_does_not_send_protocol_cancellation() {
        let (control_tx, mut control_rx) = tokio::sync::mpsc::unbounded_channel();
        let service = McpService::start(
            Arc::new(Handler),
            1,
            4,
            4,
            move |mut channels, _inbound, cancellation| async move {
                channels.data_rx.recv().await;
                loop {
                    tokio::select! {
                        outbound = channels.control_rx.recv() => {
                            let Some(McpOutbound::Notification { method, .. }) = outbound else {
                                continue;
                            };
                            control_tx.send(method).unwrap();
                        }
                        () = cancellation.cancelled() => return Ok(()),
                    }
                }
            },
        );

        assert!(matches!(
            service
                .initialize(document("{}"), Duration::from_millis(1))
                .await,
            Err(McpPeerError::Timeout)
        ));
        assert!(
            tokio::time::timeout(Duration::from_millis(20), control_rx.recv())
                .await
                .is_err(),
            "initialize timeout must not publish notifications/cancelled"
        );
        service.close(Duration::from_secs(1)).await.unwrap();
    }

    #[tokio::test]
    async fn driver_completion_drains_an_already_queued_final_response() {
        let service = McpService::start(
            Arc::new(Handler),
            4,
            4,
            4,
            |mut channels, inbound, _cancellation| async move {
                let Some(McpOutbound::Request { id, .. }) = channels.data_rx.recv().await else {
                    panic!("expected request");
                };
                inbound
                    .send(
                        incoming(format!(
                            r#"{{"jsonrpc":"2.0","id":{},"result":{{"tools":[]}}}}"#,
                            std::str::from_utf8(id.as_bytes()).unwrap()
                        ))
                        .into(),
                    )
                    .await
                    .unwrap();
                Ok(())
            },
        );
        let request = service.peer().request("tools/list", None).await.unwrap();

        let result = request.wait().await.unwrap();
        assert_eq!(result.get().as_bytes(), br#"{"tools":[]}"#);
        service.wait().await.unwrap();
    }

    #[tokio::test]
    async fn response_stream_messages_keep_the_originating_request() {
        let service = McpService::start(
            Arc::new(Handler),
            4,
            4,
            4,
            |mut channels, inbound, cancellation| async move {
                let Some(McpOutbound::Request { id, .. }) = channels.data_rx.recv().await else {
                    panic!("expected subscription request");
                };
                let acknowledgment = format!(
                    r#"{{"jsonrpc":"2.0","method":"notifications/subscriptions/acknowledged","params":{{"_meta":{{"io.modelcontextprotocol/subscriptionId":{}}},"notifications":{{"toolsListChanged":true}}}}}}"#,
                    std::str::from_utf8(id.as_bytes()).unwrap()
                );
                inbound
                    .send(McpTransportIncoming::associated(
                        incoming(acknowledgment),
                        id.clone(),
                    ))
                    .await
                    .unwrap();
                inbound
                    .send(McpTransportIncoming::associated(
                        incoming(format!(
                            r#"{{"jsonrpc":"2.0","method":"notifications/tools/list_changed","params":{{"_meta":{{"io.modelcontextprotocol/subscriptionId":{}}}}}}}"#,
                            std::str::from_utf8(id.as_bytes()).unwrap()
                        )),
                        id,
                    ))
                    .await
                    .unwrap();
                cancellation.cancelled().await;
                Ok(())
            },
        );
        let pending = service
            .peer()
            .begin_subscription(
                McpSubscriptionFilter {
                    tools_list_changed: Some(true),
                    ..McpSubscriptionFilter::default()
                },
                NonZeroUsize::new(2).unwrap(),
            )
            .await
            .unwrap();
        let mut subscription = pending.establish(Duration::from_secs(1)).await.unwrap();

        assert_eq!(
            subscription.next().await.unwrap().unwrap().method(),
            "notifications/tools/list_changed"
        );
        service.close(Duration::from_secs(1)).await.unwrap();
    }

    #[tokio::test]
    async fn inbound_admission_acknowledges_cancellation_before_and_completion_after_routing() {
        let release_first = Arc::new(tokio::sync::Notify::new());
        let (admissions_tx, mut admissions_rx) = tokio::sync::mpsc::unbounded_channel();
        let service = McpService::start(Arc::new(Handler), 4, 4, 4, {
            let release_first = release_first.clone();
            move |mut channels, inbound, _cancellation| async move {
                for ordinal in 0..2 {
                    let Some(McpOutbound::Request { id, dispatch, .. }) =
                        channels.data_rx.recv().await
                    else {
                        panic!("expected request")
                    };
                    if ordinal == 0 {
                        release_first.notified().await;
                    }
                    let (incoming, admission) = McpTransportIncoming::authoritative(
                        incoming(format!(
                            r#"{{"jsonrpc":"2.0","id":{},"result":{{"ordinal":{ordinal}}}}}"#,
                            std::str::from_utf8(id.as_bytes()).unwrap()
                        )),
                        Some(id),
                        dispatch,
                        None,
                    );
                    inbound.send(incoming).await.unwrap();
                    admissions_tx.send(admission.await.unwrap()).unwrap();
                }
                Ok(())
            }
        });

        let cancelled = service.peer().request("cancelled", None).await.unwrap();
        drop(cancelled);
        release_first.notify_one();
        assert_eq!(
            admissions_rx.recv().await.unwrap().unwrap(),
            crate::transport::InboundAdmission::Dropped
        );

        let completed = service.peer().request("completed", None).await.unwrap();
        assert_eq!(
            completed.wait().await.unwrap().get().as_bytes(),
            br#"{"ordinal":1}"#
        );
        assert_eq!(
            admissions_rx.recv().await.unwrap().unwrap(),
            crate::transport::InboundAdmission::CorrelatedCompletion
        );
        service.wait().await.unwrap();
    }

    #[tokio::test]
    async fn concurrent_wait_and_close_observe_the_same_transport_completion() {
        let cancellation_seen = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let service = Arc::new(McpService::start(Arc::new(Handler), 4, 4, 4, {
            let cancellation_seen = cancellation_seen.clone();
            let release = release.clone();
            move |_channels, _inbound, cancellation| async move {
                cancellation.cancelled().await;
                cancellation_seen.notify_waiters();
                release.notified().await;
                Ok(())
            }
        }));
        let wait_task = tokio::spawn({
            let service = service.clone();
            async move { service.wait().await }
        });
        tokio::task::yield_now().await;
        let mut close_task = tokio::spawn({
            let service = service.clone();
            async move { service.close(Duration::from_secs(1)).await }
        });
        cancellation_seen.notified().await;

        assert!(
            tokio::time::timeout(Duration::from_millis(20), &mut close_task)
                .await
                .is_err(),
            "close returned before the shared transport completion"
        );
        release.notify_waiters();
        assert_eq!(wait_task.await.unwrap(), Ok(()));
        assert_eq!(close_task.await.unwrap(), Ok(()));
    }

    #[tokio::test]
    async fn completed_driver_result_wins_over_zero_close_timeout() {
        let service = McpService::start(
            Arc::new(Handler),
            4,
            4,
            4,
            |_channels, _inbound, _cancellation| async move {
                Err(McpPeerError::Transport("completed driver".to_owned()))
            },
        );
        while !service.abort.is_finished() {
            tokio::task::yield_now().await;
        }

        let result = service.close(Duration::ZERO).await;
        assert_eq!(
            result,
            Err(McpServiceError::Peer(McpPeerError::Transport(
                "completed driver".to_owned()
            )))
        );
    }

    struct CancellationAwareHandler {
        started: Arc<tokio::sync::Notify>,
        cancelled: Arc<tokio::sync::Notify>,
    }

    #[async_trait]
    impl McpPeerHandler for CancellationAwareHandler {
        async fn handle_request(
            &self,
            request: McpServerRequest,
        ) -> Result<Arc<RawValue>, McpHandlerError> {
            self.started.notify_one();
            request.cancellation().cancelled().await;
            self.cancelled.notify_one();
            Ok(document("null"))
        }

        async fn handle_progress(&self, _notification: McpNotification) {}

        async fn handle_notification(&self, _notification: McpNotification) {}
    }

    #[tokio::test]
    async fn close_uses_the_peer_token_to_cancel_inbound_server_requests() {
        let started = Arc::new(tokio::sync::Notify::new());
        let cancelled = Arc::new(tokio::sync::Notify::new());
        let service = McpService::start(
            Arc::new(CancellationAwareHandler {
                started: started.clone(),
                cancelled: cancelled.clone(),
            }),
            4,
            4,
            4,
            {
                let cancelled = cancelled.clone();
                move |_channels, inbound, cancellation| async move {
                    inbound
                        .send(incoming(
                            r#"{"jsonrpc":"2.0","id":"roots","method":"roots/list","params":{}}"#
                                .to_owned(),
                        ).into())
                        .await
                        .unwrap();
                    cancellation.cancelled().await;
                    cancelled.notified().await;
                    Ok(())
                }
            },
        );
        started.notified().await;

        service.close(Duration::from_millis(100)).await.unwrap();
    }

    #[tokio::test]
    async fn driver_panic_during_wait_closes_peer_and_settles_pending() {
        let service = McpService::start(
            Arc::new(Handler),
            4,
            4,
            4,
            |mut channels, _inbound, _cancellation| async move {
                channels.data_rx.recv().await;
                panic!("fixture panic");
                #[allow(unreachable_code)]
                Ok(())
            },
        );
        let request = service.peer().request("tools/list", None).await.unwrap();

        assert!(matches!(
            service.wait().await,
            Err(McpServiceError::Join(_))
        ));
        assert!(service.is_closed());
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(1), request.wait()).await,
            Ok(Err(McpPeerError::Transport(_)))
        ));
    }

    #[tokio::test]
    async fn driver_panic_during_close_closes_peer_and_settles_pending() {
        let service = McpService::start(
            Arc::new(Handler),
            4,
            4,
            4,
            |mut channels, _inbound, _cancellation| async move {
                channels.data_rx.recv().await;
                panic!("fixture panic");
                #[allow(unreachable_code)]
                Ok(())
            },
        );
        let request = service.peer().request("tools/list", None).await.unwrap();

        assert!(matches!(
            service.close(Duration::from_secs(1)).await,
            Err(McpServiceError::Join(_))
        ));
        assert!(service.is_closed());
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(1), request.wait()).await,
            Ok(Err(McpPeerError::Transport(_)))
        ));
    }

    #[tokio::test]
    async fn close_settles_pending_rejects_new_work_and_is_idempotent() {
        let service = McpService::start(
            Arc::new(Handler),
            8,
            8,
            8,
            |mut channels, _inbound, cancellation| async move {
                channels.data_rx.recv().await;
                cancellation.cancelled().await;
                Ok(())
            },
        );
        let request = service.peer().request("tools/list", None).await.unwrap();
        service.close(Duration::from_secs(1)).await.unwrap();
        assert!(matches!(
            request.wait().await,
            Err(McpPeerError::Cancelled(None))
        ));
        assert!(matches!(
            service.peer().request("tools/list", None).await,
            Err(McpPeerError::Cancelled(None))
        ));
        service.close(Duration::from_secs(1)).await.unwrap();
        assert!(service.is_closed());
    }

    #[tokio::test]
    async fn close_rejects_new_work_before_transport_cleanup_finishes() {
        let cancellation_seen = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let service = Arc::new(McpService::start(Arc::new(Handler), 8, 8, 8, {
            let cancellation_seen = cancellation_seen.clone();
            let release = release.clone();
            move |_channels, _inbound, cancellation| async move {
                cancellation.cancelled().await;
                cancellation_seen.notify_one();
                release.notified().await;
                Ok(())
            }
        }));
        let closing = tokio::spawn({
            let service = service.clone();
            async move { service.close(Duration::from_secs(1)).await }
        });
        cancellation_seen.notified().await;
        assert!(matches!(
            service.peer().request("tools/list", None).await,
            Err(McpPeerError::Cancelled(None))
        ));
        release.notify_one();
        closing.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn authoritative_transport_failure_wins_over_local_close_cancellation() {
        let service = McpService::start(
            Arc::new(Handler),
            8,
            8,
            8,
            |mut channels, _inbound, cancellation| async move {
                channels.data_rx.recv().await;
                cancellation.cancelled().await;
                Err(McpPeerError::Transport(
                    "authoritative completion".to_owned(),
                ))
            },
        );
        let request = service.peer().request("tools/list", None).await.unwrap();
        let error = service.close(Duration::from_secs(1)).await.unwrap_err();
        assert_eq!(
            error,
            McpServiceError::Peer(McpPeerError::Transport(
                "authoritative completion".to_owned()
            ))
        );
        assert!(matches!(
            request.wait().await,
            Err(McpPeerError::Transport(message)) if message == "authoritative completion"
        ));
    }

    #[tokio::test]
    async fn protocol_dispatch_failure_is_retained_when_transport_only_reports_cancellation() {
        let service = McpService::start(
            Arc::new(Handler),
            8,
            8,
            8,
            |_channels, inbound, cancellation| async move {
                inbound
                    .send(incoming(
                        r#"{"jsonrpc":"2.0","method":"notifications/tools/list_changed","params":{"_meta":{"io.modelcontextprotocol/subscriptionId":99}}}"#.to_owned(),
                    ).into())
                    .await
                    .unwrap();
                cancellation.cancelled().await;
                Err(McpPeerError::Cancelled(None))
            },
        );
        let error = service.wait().await.unwrap_err();
        assert!(matches!(
            error,
            McpServiceError::Peer(McpPeerError::Protocol(_))
        ));
        assert!(service.is_closed());
    }

    #[tokio::test]
    async fn bounded_close_timeout_aborts_task_and_settles_pending() {
        let service = McpService::start(
            Arc::new(Handler),
            8,
            8,
            8,
            |mut channels, _inbound, _cancellation| async move {
                channels.data_rx.recv().await;
                std::future::pending::<Result<(), McpPeerError>>().await
            },
        );
        let request = service.peer().request("tools/list", None).await.unwrap();
        assert_eq!(
            service.close(Duration::from_millis(1)).await,
            Err(McpServiceError::ShutdownTimeout)
        );
        assert!(matches!(
            request.wait().await,
            Err(McpPeerError::Transport(message)) if message == "shutdown timed out"
        ));
    }

    #[test]
    fn service_foundation_has_no_recursive_or_sdk_lifecycle_owner() {
        let source = include_str!("service.rs")
            .split("#[cfg(test)]")
            .next()
            .unwrap();
        for forbidden in ["rmcp::", "serde_json::Value", "RunningService"] {
            assert!(
                !source.contains(forbidden),
                "forbidden dependency: {forbidden}"
            );
        }
    }
}
