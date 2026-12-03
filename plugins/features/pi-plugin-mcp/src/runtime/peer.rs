use serde_json::value::RawValue;
use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use async_trait::async_trait;
use pi_core::json::parse_raw_value;
use serde::Serialize;
use tokio::sync::{Mutex as AsyncMutex, mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::protocol::{McpErrorData, McpIncoming, McpProtocolCodec, McpRequestId};
use crate::subscription::{
    McpSubscriptionFilter, PendingMcpSubscription, SubscriptionRoute, decode_subscription_id,
    listen_params,
};

/// One outbound JSON-RPC message with arbitrary values retained as raw documents.
#[derive(Clone, Debug)]
pub(crate) enum McpOutbound {
    Request {
        id: McpRequestId,
        method: String,
        params: Option<Arc<RawValue>>,
        dispatch: CancellationToken,
        recovery: Option<McpRecoveryBudget>,
    },
    Notification {
        method: String,
        params: Option<Arc<RawValue>>,
    },
    Response {
        id: McpRequestId,
        result: Arc<RawValue>,
        origin: Option<McpResponseOrigin>,
    },
    Error {
        id: McpRequestId,
        error: McpHandlerError,
        origin: Option<McpResponseOrigin>,
    },
}

#[derive(Clone, Debug, Default)]
pub(crate) struct McpRecoveryBudget(Arc<AtomicBool>);

impl McpRecoveryBudget {
    pub(crate) fn try_spend(&self) -> bool {
        self.0
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InboundAdmission {
    Published,
    CorrelatedCompletion,
    Dropped,
}

pub(crate) struct McpRouteAdmission {
    disposition: InboundAdmission,
    completion_dispatch: Option<CancellationToken>,
}

impl McpRouteAdmission {
    fn new(disposition: InboundAdmission, completion_dispatch: Option<CancellationToken>) -> Self {
        Self {
            disposition,
            completion_dispatch,
        }
    }

    pub(crate) fn disposition(&self) -> InboundAdmission {
        self.disposition
    }

    pub(crate) fn finish(self) {
        if let Some(dispatch) = self.completion_dispatch {
            dispatch.cancel();
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct McpResponseOrigin {
    session: Option<Arc<str>>,
    protocol: Option<String>,
}

impl McpResponseOrigin {
    pub(crate) fn new(session: Option<Arc<str>>, protocol: Option<String>) -> Self {
        Self { session, protocol }
    }

    pub(crate) fn session(&self) -> Option<&Arc<str>> {
        self.session.as_ref()
    }

    pub(crate) fn protocol(&self) -> Option<&str> {
        self.protocol.as_deref()
    }
}

/// The two independently bounded peer-to-transport lanes.
pub(crate) struct McpPeerChannels {
    pub(crate) control_rx: mpsc::Receiver<McpOutbound>,
    pub(crate) data_rx: mpsc::Receiver<McpOutbound>,
}

#[derive(Clone, Debug, thiserror::Error)]
pub(crate) enum McpPeerError {
    #[error("MCP peer is closed")]
    Closed,
    #[error("MCP transport closed")]
    TransportClosed,
    #[error("MCP server does not implement server/discover")]
    DiscoveryUnsupported,
    #[error("MCP transport failed: {0}")]
    Transport(String),
    #[error("MCP HTTP transport failed")]
    Http(Arc<McpHttpFailure>),
    #[error("MCP protocol failed: {0}")]
    Protocol(String),
    #[error("MCP request was cancelled")]
    Cancelled(Option<String>),
    #[error("MCP request timed out")]
    Timeout,
    #[error("MCP remote error")]
    Remote(Box<McpErrorData>),
    #[error("MCP uncorrelated remote error")]
    UncorrelatedRemote(Box<McpErrorData>),
    #[error("MCP subscription lagged at capacity {capacity}")]
    SubscriptionLagged { capacity: usize },
}

impl PartialEq for McpPeerError {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Closed, Self::Closed)
            | (Self::TransportClosed, Self::TransportClosed)
            | (Self::DiscoveryUnsupported, Self::DiscoveryUnsupported)
            | (Self::Timeout, Self::Timeout) => true,
            (Self::Transport(left), Self::Transport(right))
            | (Self::Protocol(left), Self::Protocol(right)) => left == right,
            (Self::Cancelled(left), Self::Cancelled(right)) => left == right,
            (Self::Http(left), Self::Http(right)) => left == right,
            (
                Self::SubscriptionLagged { capacity: left },
                Self::SubscriptionLagged { capacity: right },
            ) => left == right,
            (Self::Remote(left), Self::Remote(right))
            | (Self::UncorrelatedRemote(left), Self::UncorrelatedRemote(right)) => {
                left.code() == right.code()
                    && left.message() == right.message()
                    && left.raw().get().as_bytes() == right.raw().get().as_bytes()
            }
            _ => false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum McpHttpFailure {
    Authentication {
        challenge: Option<String>,
        requires_sign_in: bool,
    },
    SessionExpired,
    Status {
        status: u16,
        transient: bool,
    },
    Network {
        transient: bool,
    },
    Protocol,
}

impl McpHttpFailure {
    pub(crate) fn transient(&self) -> bool {
        matches!(
            self,
            Self::Status {
                transient: true,
                ..
            } | Self::Network { transient: true }
        )
    }
}

impl Eq for McpPeerError {}

/// Typed error returned by a client-side server-request handler.
#[derive(Clone, Debug)]
pub(crate) struct McpHandlerError {
    code: i32,
    message: String,
    data: Option<Arc<RawValue>>,
}

impl McpHandlerError {
    pub(crate) fn new(code: i32, message: impl Into<String>, data: Option<Arc<RawValue>>) -> Self {
        Self {
            code,
            message: message.into(),
            data,
        }
    }

    pub(crate) fn code(&self) -> i32 {
        self.code
    }

    pub(crate) fn message(&self) -> &str {
        &self.message
    }

    pub(crate) fn data(&self) -> Option<&Arc<RawValue>> {
        self.data.as_ref()
    }
}

/// One inbound server request, including its service-lifetime cancellation token.
#[derive(Clone, Debug)]
#[allow(dead_code)]
pub(crate) struct McpServerRequest {
    id: McpRequestId,
    method: String,
    params: Option<Arc<RawValue>>,
    cancellation: CancellationToken,
    origin: Option<McpResponseOrigin>,
}

#[allow(dead_code)]
impl McpServerRequest {
    pub(crate) fn id(&self) -> &McpRequestId {
        &self.id
    }

    pub(crate) fn method(&self) -> &str {
        &self.method
    }

    pub(crate) fn params(&self) -> Option<&Arc<RawValue>> {
        self.params.as_ref()
    }

    pub(crate) fn cancellation(&self) -> &CancellationToken {
        &self.cancellation
    }

    pub(crate) fn origin(&self) -> Option<&McpResponseOrigin> {
        self.origin.as_ref()
    }
}

/// One inbound notification routed without materializing its params.
#[derive(Clone, Debug)]
pub(crate) struct McpNotification {
    method: String,
    params: Option<Arc<RawValue>>,
}

impl McpNotification {
    pub(crate) fn method(&self) -> &str {
        &self.method
    }

    pub(crate) fn params(&self) -> Option<&Arc<RawValue>> {
        self.params.as_ref()
    }
}

#[async_trait]
pub(crate) trait McpPeerHandler: Send + Sync + 'static {
    async fn handle_request(
        &self,
        request: McpServerRequest,
    ) -> Result<Arc<RawValue>, McpHandlerError>;

    async fn handle_progress(&self, notification: McpNotification);

    async fn handle_notification(&self, notification: McpNotification);
}

type PendingResult = Result<Arc<RawValue>, McpPeerError>;

struct PendingRequest {
    responder: oneshot::Sender<PendingResult>,
    dispatch: CancellationToken,
    cancellation: Option<mpsc::OwnedPermit<McpOutbound>>,
}

/// Pi-owned request correlation and inbound dispatch state.
pub(crate) struct McpPeer {
    admission: Mutex<()>,
    pending: Mutex<HashMap<McpRequestId, PendingRequest>>,
    subscriptions: Mutex<HashMap<McpRequestId, SubscriptionRoute>>,
    inbound: Mutex<HashMap<McpRequestId, CancellationToken>>,
    next_id: AtomicU64,
    control_tx: mpsc::Sender<McpOutbound>,
    cancellation_tx: mpsc::Sender<McpOutbound>,
    cancellation_task: AsyncMutex<Option<JoinHandle<()>>>,
    data_tx: mpsc::Sender<McpOutbound>,
    cancellation: CancellationToken,
    handler: Arc<dyn McpPeerHandler>,
    accepting: AtomicBool,
    closed: AtomicBool,
    terminal: Mutex<Option<McpPeerError>>,
    request_meta: Mutex<Option<Arc<RawValue>>>,
}

impl McpPeer {
    pub(crate) fn with_capacities(
        handler: Arc<dyn McpPeerHandler>,
        control_capacity: usize,
        data_capacity: usize,
    ) -> (Arc<Self>, McpPeerChannels) {
        assert!(
            control_capacity > 0,
            "MCP control capacity must be non-zero"
        );
        assert!(data_capacity > 0, "MCP data capacity must be non-zero");
        let (control_tx, control_rx) = mpsc::channel(control_capacity);
        let (cancellation_tx, mut cancellation_rx) = mpsc::channel(control_capacity);
        let (data_tx, data_rx) = mpsc::channel(data_capacity);
        let cancellation = CancellationToken::new();
        let dispatch_cancellation = cancellation.clone();
        let dispatch_control = control_tx.clone();
        let cancellation_task = tokio::spawn(async move {
            loop {
                let outbound = tokio::select! {
                    biased;
                    () = dispatch_cancellation.cancelled() => return,
                    outbound = cancellation_rx.recv() => outbound,
                };
                let Some(outbound) = outbound else {
                    return;
                };
                let sent = tokio::select! {
                    biased;
                    () = dispatch_cancellation.cancelled() => return,
                    sent = dispatch_control.send(outbound) => sent,
                };
                if sent.is_err() {
                    return;
                }
            }
        });
        (
            Arc::new(Self {
                admission: Mutex::new(()),
                pending: Mutex::new(HashMap::new()),
                subscriptions: Mutex::new(HashMap::new()),
                inbound: Mutex::new(HashMap::new()),
                next_id: AtomicU64::new(1),
                control_tx,
                cancellation_tx,
                cancellation_task: AsyncMutex::new(Some(cancellation_task)),
                data_tx,
                cancellation,
                handler,
                accepting: AtomicBool::new(true),
                closed: AtomicBool::new(false),
                terminal: Mutex::new(None),
                request_meta: Mutex::new(None),
            }),
            McpPeerChannels {
                control_rx,
                data_rx,
            },
        )
    }

    pub(crate) fn cancellation(&self) -> CancellationToken {
        self.cancellation.clone()
    }

    pub(crate) fn is_closed(&self) -> bool {
        !self.accepting.load(Ordering::Acquire) || self.closed.load(Ordering::Acquire)
    }

    pub(crate) fn retire(&self) {
        let _admission = lock(&self.admission);
        self.accepting.store(false, Ordering::Release);
    }

    pub(crate) fn set_request_meta(&self, meta: Arc<RawValue>) {
        *lock(&self.request_meta) = Some(meta);
    }

    #[cfg(test)]
    pub(crate) fn pending_len(&self) -> usize {
        lock(&self.pending).len()
    }

    pub(crate) async fn request(
        self: &Arc<Self>,
        method: impl Into<String>,
        params: Option<Arc<RawValue>>,
    ) -> Result<McpRequestHandle, McpPeerError> {
        self.request_with_options(method, params, true, None).await
    }

    pub(crate) async fn request_with_recovery(
        self: &Arc<Self>,
        method: impl Into<String>,
        params: Option<Arc<RawValue>>,
        recovery: McpRecoveryBudget,
    ) -> Result<McpRequestHandle, McpPeerError> {
        self.request_with_options(method, params, true, Some(recovery))
            .await
    }

    pub(crate) async fn request_without_progress(
        self: &Arc<Self>,
        method: impl Into<String>,
        params: Option<Arc<RawValue>>,
    ) -> Result<McpRequestHandle, McpPeerError> {
        self.request_with_options(method, params, false, None).await
    }

    async fn request_with_options(
        self: &Arc<Self>,
        method: impl Into<String>,
        params: Option<Arc<RawValue>>,
        progress: bool,
        recovery: Option<McpRecoveryBudget>,
    ) -> Result<McpRequestHandle, McpPeerError> {
        {
            let _admission = lock(&self.admission);
            self.ensure_open()?;
        }
        let cancellation = self
            .cancellation_tx
            .clone()
            .reserve_owned()
            .await
            .map_err(|_| self.terminal_error())?;
        let id = self.allocate_id()?;
        let (responder, receiver) = oneshot::channel();
        let dispatch = CancellationToken::new();
        {
            let _admission = lock(&self.admission);
            self.ensure_open()?;
            lock(&self.pending).insert(
                id.clone(),
                PendingRequest {
                    responder,
                    dispatch: dispatch.clone(),
                    cancellation: Some(cancellation),
                },
            );
        }
        let mut registration = PendingRegistration::new(Arc::downgrade(self), id.clone());
        let request_meta = lock(&self.request_meta).clone();
        let params = if progress || request_meta.is_some() {
            Some(params_with_request_meta(
                params,
                request_meta.as_ref(),
                progress.then_some(&id),
            )?)
        } else {
            params
        };
        let outbound = McpOutbound::Request {
            id: id.clone(),
            method: method.into(),
            params,
            dispatch,
            recovery,
        };
        let permit = self.data_tx.reserve().await.map_err(|_| {
            registration.remove();
            self.terminal_error()
        })?;
        let _admission = lock(&self.admission);
        if let Err(error) = self.ensure_open() {
            registration.remove();
            return Err(error);
        }
        permit.send(outbound);
        registration.disarm();
        Ok(McpRequestHandle {
            id,
            receiver: Some(receiver),
            peer: Arc::downgrade(self),
            armed: true,
        })
    }

    pub(crate) async fn begin_subscription(
        self: &Arc<Self>,
        filter: McpSubscriptionFilter,
        capacity: NonZeroUsize,
    ) -> Result<PendingMcpSubscription, McpPeerError> {
        {
            let _admission = lock(&self.admission);
            self.ensure_open()?;
        }
        let cancellation = self
            .cancellation_tx
            .clone()
            .reserve_owned()
            .await
            .map_err(|_| self.terminal_error())?;
        let params = listen_params(&filter)?;
        let id = self.allocate_id()?;
        let (responder, receiver) = oneshot::channel();
        let dispatch = CancellationToken::new();
        let (notification_tx, notification_rx) = mpsc::channel(capacity.get());
        {
            let _admission = lock(&self.admission);
            self.ensure_open()?;
            lock(&self.pending).insert(
                id.clone(),
                PendingRequest {
                    responder,
                    dispatch: dispatch.clone(),
                    cancellation: Some(cancellation),
                },
            );
            lock(&self.subscriptions).insert(
                id.clone(),
                SubscriptionRoute {
                    sender: notification_tx,
                    capacity: capacity.get(),
                },
            );
        }
        let mut registration = PendingRegistration::subscription(Arc::downgrade(self), id.clone());
        let permit = self.data_tx.reserve().await.map_err(|_| {
            registration.remove();
            self.terminal_error()
        })?;
        let _admission = lock(&self.admission);
        if let Err(error) = self.ensure_open() {
            registration.remove();
            return Err(error);
        }
        permit.send(McpOutbound::Request {
            id: id.clone(),
            method: "subscriptions/listen".to_owned(),
            params: Some(params),
            dispatch,
            recovery: None,
        });
        registration.disarm();
        let request = McpRequestHandle {
            id: id.clone(),
            receiver: Some(receiver),
            peer: Arc::downgrade(self),
            armed: true,
        };
        Ok(PendingMcpSubscription::new(
            id,
            filter,
            notification_rx,
            request,
            Arc::downgrade(self),
        ))
    }

    pub(crate) async fn notify(
        &self,
        method: impl Into<String>,
        params: Option<Arc<RawValue>>,
    ) -> Result<(), McpPeerError> {
        {
            let _admission = lock(&self.admission);
            self.ensure_open()?;
        }
        let permit = self
            .data_tx
            .reserve()
            .await
            .map_err(|_| self.terminal_error())?;
        let _admission = lock(&self.admission);
        self.ensure_open()?;
        permit.send(McpOutbound::Notification {
            method: method.into(),
            params,
        });
        Ok(())
    }

    #[cfg(test)]
    pub(crate) async fn route(self: &Arc<Self>, incoming: McpIncoming) -> Result<(), McpPeerError> {
        self.route_transport(incoming, None, None).await?.finish();
        Ok(())
    }

    #[cfg(test)]
    pub(crate) async fn route_associated(
        self: &Arc<Self>,
        incoming: McpIncoming,
        associated_request: Option<McpRequestId>,
    ) -> Result<(), McpPeerError> {
        self.route_transport(incoming, associated_request, None)
            .await?
            .finish();
        Ok(())
    }

    pub(crate) async fn route_transport(
        self: &Arc<Self>,
        incoming: McpIncoming,
        associated_request: Option<McpRequestId>,
        origin: Option<McpResponseOrigin>,
    ) -> Result<McpRouteAdmission, McpPeerError> {
        match incoming {
            McpIncoming::Response { id, result, .. } => Ok(
                if let Some(dispatch) = self.complete_response(&id, Ok(result)) {
                    McpRouteAdmission::new(InboundAdmission::CorrelatedCompletion, Some(dispatch))
                } else {
                    McpRouteAdmission::new(InboundAdmission::Dropped, None)
                },
            ),
            McpIncoming::Error {
                id: Some(id),
                error,
                ..
            } => Ok(
                if let Some(dispatch) =
                    self.complete_response(&id, Err(McpPeerError::Remote(Box::new(error))))
                {
                    McpRouteAdmission::new(InboundAdmission::CorrelatedCompletion, Some(dispatch))
                } else {
                    McpRouteAdmission::new(InboundAdmission::Dropped, None)
                },
            ),
            McpIncoming::Error { id: None, .. } => {
                Ok(McpRouteAdmission::new(InboundAdmission::Dropped, None))
            }
            McpIncoming::Notification { method, params, .. } => {
                self.route_notification(method, params, associated_request.as_ref())
                    .await?;
                Ok(McpRouteAdmission::new(InboundAdmission::Published, None))
            }
            McpIncoming::Request {
                id, method, params, ..
            } => {
                self.route_request(id, method, params, origin)?;
                Ok(McpRouteAdmission::new(InboundAdmission::Published, None))
            }
            McpIncoming::Batch {
                messages,
                terminal_error,
                ..
            } => {
                for message in messages {
                    let admission = Box::pin(self.route_transport(
                        message,
                        associated_request.clone(),
                        origin.clone(),
                    ))
                    .await?;
                    if admission.disposition() == InboundAdmission::CorrelatedCompletion {
                        return Ok(admission);
                    }
                }
                if let Some(error) = terminal_error {
                    return Err(McpPeerError::Protocol(error.to_string()));
                }
                Ok(McpRouteAdmission::new(InboundAdmission::Published, None))
            }
        }
    }

    pub(crate) fn fail_nowait(&self, error: McpPeerError) {
        {
            let mut terminal = lock(&self.terminal);
            if terminal.is_some() {
                return;
            }
            *terminal = Some(error.clone());
        }
        self.accepting.store(false, Ordering::Release);
        self.closed.store(true, Ordering::Release);
        self.cancellation.cancel();
        let pending = std::mem::take(&mut *lock(&self.pending));
        for (_, pending) in pending {
            pending.dispatch.cancel();
            let _ = pending.responder.send(Err(error.clone()));
        }
        lock(&self.subscriptions).clear();
        let inbound = std::mem::take(&mut *lock(&self.inbound));
        for (_, cancellation) in inbound {
            cancellation.cancel();
        }
    }

    pub(crate) async fn fail(&self, error: McpPeerError) {
        self.fail_nowait(error);
        if let Some(task) = self.cancellation_task.lock().await.take() {
            let _ = task.await;
        }
    }

    fn route_request(
        self: &Arc<Self>,
        id: McpRequestId,
        method: String,
        params: Option<Arc<RawValue>>,
        origin: Option<McpResponseOrigin>,
    ) -> Result<(), McpPeerError> {
        self.ensure_open()?;
        let cancellation = self.cancellation.child_token();
        {
            let mut inbound = lock(&self.inbound);
            if inbound.contains_key(&id) {
                return Err(McpPeerError::Protocol(
                    "duplicate inbound request id".to_owned(),
                ));
            }
            inbound.insert(id.clone(), cancellation.clone());
        }
        let peer = self.clone();
        let handler = self.handler.clone();
        tokio::spawn(async move {
            let response = handler
                .handle_request(McpServerRequest {
                    id: id.clone(),
                    method,
                    params,
                    cancellation,
                    origin: origin.clone(),
                })
                .await;
            lock(&peer.inbound).remove(&id);
            if peer.is_closed() {
                return;
            }
            let outbound = match response {
                Ok(result) => McpOutbound::Response {
                    id: id.clone(),
                    result,
                    origin,
                },
                Err(error) => McpOutbound::Error {
                    id: id.clone(),
                    error,
                    origin,
                },
            };
            let _ = peer.control_tx.send(outbound).await;
        });
        Ok(())
    }

    async fn route_notification(
        &self,
        method: String,
        params: Option<Arc<RawValue>>,
        associated_request: Option<&McpRequestId>,
    ) -> Result<(), McpPeerError> {
        let notification = McpNotification { method, params };
        if notification.method == "notifications/cancelled" {
            let (id, reason) = decode_cancellation(notification.params())?;
            if let Some(id) = id {
                if self.has_subscription(&id) {
                    return self.route_subscription(&id, notification);
                }
                let inbound = lock(&self.inbound)
                    .iter()
                    .find(|(registered, _)| registered.matches_response(&id))
                    .map(|(_, cancellation)| cancellation.clone());
                if let Some(cancellation) = inbound {
                    cancellation.cancel();
                    return Ok(());
                }
                self.complete_response(&id, Err(McpPeerError::Cancelled(reason)));
            }
            return Ok(());
        }
        if let Some(route_id) = associated_request.filter(|id| self.has_subscription(id)) {
            return self.route_subscription(route_id, notification);
        }
        let tagged_id = decode_subscription_id(notification.params())?;
        if let Some(route_id) = tagged_id.as_ref() {
            return self.route_subscription(route_id, notification);
        }
        if notification.method == "notifications/subscriptions/acknowledged" {
            return Err(McpPeerError::Protocol(
                "subscription acknowledgment missing ID".to_owned(),
            ));
        }
        if notification.method == "notifications/progress" {
            self.handler.handle_progress(notification).await;
        } else {
            self.handler.handle_notification(notification).await;
        }
        Ok(())
    }

    fn route_subscription(
        &self,
        id: &McpRequestId,
        notification: McpNotification,
    ) -> Result<(), McpPeerError> {
        let (route_id, sender, capacity) = {
            let subscriptions = lock(&self.subscriptions);
            subscriptions
                .iter()
                .find(|(registered, _)| registered.matches_response(id))
                .map(|(registered, route)| {
                    (registered.clone(), route.sender.clone(), route.capacity)
                })
        }
        .ok_or_else(|| {
            McpPeerError::Protocol("notification references an unknown subscription".to_owned())
        })?;
        match sender.try_send(notification) {
            Ok(()) => Ok(()),
            Err(mpsc::error::TrySendError::Full(_)) => {
                self.unregister_subscription(&route_id);
                if let Some(cancellation) =
                    self.remove_pending(&route_id, McpPeerError::SubscriptionLagged { capacity })
                {
                    self.send_cancellation_nowait(
                        cancellation,
                        &route_id,
                        Some("subscription notification buffer full"),
                    );
                }
                Ok(())
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                self.cancel_subscription_nowait(
                    &route_id,
                    "subscription notification receiver closed",
                );
                Ok(())
            }
        }
    }

    fn has_subscription(&self, id: &McpRequestId) -> bool {
        lock(&self.subscriptions)
            .keys()
            .any(|registered| registered.matches_response(id))
    }

    pub(crate) fn unregister_subscription(&self, id: &McpRequestId) {
        let key = lock(&self.subscriptions)
            .keys()
            .find(|registered| registered.matches_response(id))
            .cloned();
        if let Some(key) = key {
            lock(&self.subscriptions).remove(&key);
        }
    }

    pub(crate) fn unregister_subscription_request(&self, id: &McpRequestId) {
        self.unregister_subscription(id);
        if let Some(pending) = lock(&self.pending).remove(id) {
            pending.dispatch.cancel();
        }
    }

    pub(crate) async fn cancel_subscription(&self, id: &McpRequestId, reason: Option<String>) {
        self.unregister_subscription(id);
        let _ = self.cancel_request(id, reason).await;
    }

    pub(crate) fn cancel_subscription_nowait(&self, id: &McpRequestId, reason: &'static str) {
        self.unregister_subscription(id);
        self.cancel_request_nowait(id, reason);
    }

    pub(crate) fn timeout_subscription_nowait(&self, id: &McpRequestId) {
        self.unregister_subscription(id);
        self.timeout_request_nowait(id);
    }

    fn complete_response(
        &self,
        id: &McpRequestId,
        result: PendingResult,
    ) -> Option<CancellationToken> {
        let pending = {
            let mut pending = lock(&self.pending);
            if let Some(pending) = pending.remove(id) {
                Some((id.clone(), pending))
            } else {
                let compatible = pending
                    .keys()
                    .find(|request_id| request_id.matches_response(id))
                    .cloned();
                compatible.and_then(|request_id| {
                    pending
                        .remove(&request_id)
                        .map(|pending| (request_id, pending))
                })
            }
        };
        if let Some((request_id, pending)) = pending {
            self.unregister_subscription(&request_id);
            let _ = pending.responder.send(result);
            Some(pending.dispatch)
        } else {
            None
        }
    }

    pub(crate) fn fail_request(&self, id: &McpRequestId, error: McpPeerError) {
        if let Some(dispatch) = self.complete_response(id, Err(error)) {
            dispatch.cancel();
        }
    }

    async fn cancel_request(
        &self,
        id: &McpRequestId,
        reason: Option<String>,
    ) -> Result<(), McpPeerError> {
        let Some(cancellation) = self.remove_pending(id, McpPeerError::Cancelled(reason.clone()))
        else {
            return Ok(());
        };
        let params = cancellation_params(id, reason.as_deref())?;
        cancellation.send(McpOutbound::Notification {
            method: "notifications/cancelled".to_owned(),
            params: Some(params),
        });
        Ok(())
    }

    fn cancel_request_nowait(&self, id: &McpRequestId, reason: &'static str) {
        let Some(cancellation) =
            self.remove_pending(id, McpPeerError::Cancelled(Some(reason.to_owned())))
        else {
            return;
        };
        self.send_cancellation_nowait(cancellation, id, Some(reason));
    }

    fn send_cancellation_nowait(
        &self,
        cancellation: mpsc::OwnedPermit<McpOutbound>,
        id: &McpRequestId,
        reason: Option<&str>,
    ) {
        let Ok(params) = cancellation_params(id, reason) else {
            return;
        };
        cancellation.send(McpOutbound::Notification {
            method: "notifications/cancelled".to_owned(),
            params: Some(params),
        });
    }

    fn timeout_request_nowait(&self, id: &McpRequestId) {
        let Some(cancellation) = self.remove_pending(id, McpPeerError::Timeout) else {
            return;
        };
        self.send_cancellation_nowait(cancellation, id, Some("request timed out"));
    }

    fn timeout_request_without_notification(&self, id: &McpRequestId) {
        let _ = self.remove_pending(id, McpPeerError::Timeout);
    }

    fn remove_pending(
        &self,
        id: &McpRequestId,
        error: McpPeerError,
    ) -> Option<mpsc::OwnedPermit<McpOutbound>> {
        let pending = lock(&self.pending).remove(id);
        pending.and_then(|mut pending| {
            pending.dispatch.cancel();
            let _ = pending.responder.send(Err(error));
            pending.cancellation.take()
        })
    }

    fn allocate_id(&self) -> Result<McpRequestId, McpPeerError> {
        let value = self
            .next_id
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
                (current <= i64::MAX as u64).then(|| current + 1)
            })
            .map_err(|_| McpPeerError::Protocol("request id space exhausted".to_owned()))?;
        let value = i64::try_from(value)
            .map_err(|_| McpPeerError::Protocol("request id space exhausted".to_owned()))?;
        McpProtocolCodec::standard()
            .numeric_request_id(value)
            .map_err(|error| McpPeerError::Protocol(error.to_string()))
    }

    fn ensure_open(&self) -> Result<(), McpPeerError> {
        if !self.accepting.load(Ordering::Acquire) {
            return Err(lock(&self.terminal)
                .clone()
                .unwrap_or(McpPeerError::Cancelled(None)));
        }
        if self.closed.load(Ordering::Acquire) {
            Err(self.terminal_error())
        } else {
            Ok(())
        }
    }

    fn terminal_error(&self) -> McpPeerError {
        lock(&self.terminal)
            .clone()
            .unwrap_or(McpPeerError::TransportClosed)
    }
}

fn progress_meta(id: &McpRequestId) -> Result<Arc<RawValue>, McpPeerError> {
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Meta<'a> {
        progress_token: &'a RawValue,
    }
    raw_json(&Meta {
        progress_token: id.raw(),
    })
}

fn params_with_request_meta(
    params: Option<Arc<RawValue>>,
    request_meta: Option<&Arc<RawValue>>,
    progress: Option<&McpRequestId>,
) -> Result<Arc<RawValue>, McpPeerError> {
    use serde::ser::SerializeMap;
    use serde::{Serialize, Serializer};

    struct RawObject<'a>(&'a [(String, Arc<RawValue>)]);

    impl Serialize for RawObject<'_> {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            let mut map = serializer.serialize_map(Some(self.0.len()))?;
            for (key, value) in self.0 {
                map.serialize_entry(key, value)?;
            }
            map.end()
        }
    }

    struct Params<'a> {
        members: &'a [(String, Arc<RawValue>)],
        meta: RawObject<'a>,
    }

    impl Serialize for Params<'_> {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            let mut map = serializer.serialize_map(Some(self.members.len() + 1))?;
            for (key, value) in self.members {
                map.serialize_entry(key, value)?;
            }
            map.serialize_entry("_meta", &self.meta)?;
            map.end()
        }
    }

    let params = match params {
        Some(params) => params,
        None => {
            parse_raw_value(b"{}").map_err(|error| McpPeerError::Protocol(error.to_string()))?
        }
    };
    let mut members = crate::wire::raw_members(&params)
        .map_err(|error| McpPeerError::Protocol(error.to_string()))?;
    let existing_meta = members
        .iter()
        .position(|(key, _)| key == "_meta")
        .map(|index| members.remove(index).1);
    let mut meta = existing_meta
        .as_ref()
        .map(|value| crate::wire::raw_members(value))
        .transpose()
        .map_err(|error| McpPeerError::Protocol(error.to_string()))?
        .unwrap_or_default();
    if let Some(request_meta) = request_meta {
        let request_meta = crate::wire::raw_members(request_meta)
            .map_err(|error| McpPeerError::Protocol(error.to_string()))?;
        meta.retain(|(key, _)| !request_meta.iter().any(|(required, _)| required == key));
        meta.extend(request_meta);
    }
    if let Some(id) = progress {
        meta.retain(|(key, _)| key != "progressToken");
        meta.extend(
            crate::wire::raw_members(&progress_meta(id)?)
                .map_err(|error| McpPeerError::Protocol(error.to_string()))?,
        );
    }
    raw_json(&Params {
        members: &members,
        meta: RawObject(&meta),
    })
}

pub(crate) struct McpRequestHandle {
    id: McpRequestId,
    receiver: Option<oneshot::Receiver<PendingResult>>,
    peer: Weak<McpPeer>,
    armed: bool,
}

impl McpRequestHandle {
    pub(crate) fn id(&self) -> &McpRequestId {
        &self.id
    }

    #[cfg(test)]
    pub(crate) async fn wait(mut self) -> PendingResult {
        self.receive().await
    }

    pub(crate) async fn receive(&mut self) -> PendingResult {
        let result = match self.receiver.as_mut() {
            Some(receiver) => receiver.await.unwrap_or(Err(McpPeerError::TransportClosed)),
            None => Err(McpPeerError::Closed),
        };
        self.armed = false;
        result
    }

    pub(crate) fn disarm(&mut self) {
        self.armed = false;
    }

    pub(crate) async fn wait_with_timeout(mut self, timeout: Duration) -> PendingResult {
        self.wait_with_timeout_policy(timeout, true).await
    }

    pub(crate) async fn wait_with_timeout_without_cancellation(
        mut self,
        timeout: Duration,
    ) -> PendingResult {
        self.wait_with_timeout_policy(timeout, false).await
    }

    async fn wait_with_timeout_policy(
        &mut self,
        timeout: Duration,
        notify_remote: bool,
    ) -> PendingResult {
        let Some(receiver) = self.receiver.as_mut() else {
            self.armed = false;
            return Err(McpPeerError::Closed);
        };
        match tokio::time::timeout(timeout, receiver).await {
            Ok(result) => {
                self.armed = false;
                result.unwrap_or(Err(McpPeerError::TransportClosed))
            }
            Err(_) => {
                if let Some(peer) = self.peer.upgrade() {
                    if notify_remote {
                        peer.timeout_request_nowait(&self.id);
                    } else {
                        peer.timeout_request_without_notification(&self.id);
                    }
                }
                self.armed = false;
                Err(McpPeerError::Timeout)
            }
        }
    }

    pub(crate) async fn cancel(mut self, reason: Option<String>) -> Result<(), McpPeerError> {
        if let Some(peer) = self.peer.upgrade() {
            peer.cancel_request(&self.id, reason).await?;
        }
        self.armed = false;
        Ok(())
    }
}

impl Drop for McpRequestHandle {
    fn drop(&mut self) {
        if self.armed
            && let Some(peer) = self.peer.upgrade()
        {
            peer.cancel_request_nowait(&self.id, "request handle dropped");
        }
    }
}

struct PendingRegistration {
    peer: Weak<McpPeer>,
    id: McpRequestId,
    subscription: bool,
    armed: bool,
}

impl PendingRegistration {
    fn new(peer: Weak<McpPeer>, id: McpRequestId) -> Self {
        Self {
            peer,
            id,
            subscription: false,
            armed: true,
        }
    }

    fn subscription(peer: Weak<McpPeer>, id: McpRequestId) -> Self {
        Self {
            peer,
            id,
            subscription: true,
            armed: true,
        }
    }

    fn remove(&mut self) {
        if let Some(peer) = self.peer.upgrade() {
            lock(&peer.pending).remove(&self.id);
            if self.subscription {
                peer.unregister_subscription(&self.id);
            }
        }
        self.armed = false;
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for PendingRegistration {
    fn drop(&mut self) {
        if self.armed
            && let Some(peer) = self.peer.upgrade()
        {
            lock(&peer.pending).remove(&self.id);
            if self.subscription {
                peer.unregister_subscription(&self.id);
            }
        }
    }
}

fn cancellation_params(
    id: &McpRequestId,
    reason: Option<&str>,
) -> Result<Arc<RawValue>, McpPeerError> {
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Params<'a> {
        request_id: &'a RawValue,
        #[serde(skip_serializing_if = "Option::is_none")]
        reason: Option<&'a str>,
    }
    raw_json(&Params {
        request_id: id_raw(id),
        reason,
    })
}

fn id_raw(id: &McpRequestId) -> &Arc<RawValue> {
    match id {
        McpRequestId::String { raw, .. } | McpRequestId::Number { raw, .. } => raw,
    }
}

pub(crate) fn decode_cancellation(
    params: Option<&Arc<RawValue>>,
) -> Result<(Option<McpRequestId>, Option<String>), McpPeerError> {
    let Some(params) = params else {
        return Ok((None, None));
    };
    if !params.get().starts_with('{') {
        return Err(McpPeerError::Protocol(
            "notifications/cancelled params must be an object".to_owned(),
        ));
    }
    let request_id = crate::wire::member(params, "requestId")
        .map_err(|error| McpPeerError::Protocol(error.to_string()))?;
    let reason = crate::wire::member(params, "reason")
        .map_err(|error| McpPeerError::Protocol(error.to_string()))?;
    let request_id = request_id
        .as_ref()
        .map(|raw| {
            McpProtocolCodec::standard()
                .decode_request_id(raw)
                .map_err(|error| McpPeerError::Protocol(error.to_string()))
        })
        .transpose()?;
    let reason = reason
        .as_ref()
        .map(|raw| {
            serde_json::from_str(raw.get())
                .map_err(|error| McpPeerError::Protocol(error.to_string()))
        })
        .transpose()?;
    Ok((request_id, reason))
}

fn raw_json(value: &impl Serialize) -> Result<Arc<RawValue>, McpPeerError> {
    let bytes =
        serde_json::to_vec(value).map_err(|error| McpPeerError::Protocol(error.to_string()))?;
    parse_raw_value(&bytes).map_err(|error| McpPeerError::Protocol(error.to_string()))
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::num::NonZeroUsize;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use super::*;
    use crate::protocol::{McpIncoming, McpProtocolCodec, McpRequestId};
    use async_trait::async_trait;

    fn document(raw: &str) -> Arc<RawValue> {
        pi_core::json::parse_raw_value(raw.as_bytes()).unwrap()
    }

    fn incoming(raw: &str) -> McpIncoming {
        McpProtocolCodec::standard()
            .decode(raw.as_bytes().to_vec())
            .unwrap()
    }

    #[derive(Default)]
    struct RecordingHandler {
        progress: Mutex<Vec<Vec<u8>>>,
        notifications: Mutex<Vec<String>>,
        requests: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl McpPeerHandler for RecordingHandler {
        async fn handle_request(
            &self,
            request: McpServerRequest,
        ) -> Result<Arc<RawValue>, McpHandlerError> {
            self.requests
                .lock()
                .unwrap()
                .push(request.method().to_owned());
            Ok(document(r#"{"roots":[]}"#))
        }

        async fn handle_progress(&self, notification: McpNotification) {
            self.progress
                .lock()
                .unwrap()
                .push(notification.params().unwrap().get().as_bytes().to_vec());
        }

        async fn handle_notification(&self, notification: McpNotification) {
            self.notifications
                .lock()
                .unwrap()
                .push(notification.method().to_owned());
        }
    }

    #[tokio::test]
    async fn allocates_distinct_ids_and_registers_before_data_publication() {
        let handler = Arc::new(RecordingHandler::default());
        let (peer, mut channels) = McpPeer::with_capacities(handler, 4, 1);
        peer.notify("test/fill", None).await.unwrap();

        let blocked = tokio::spawn({
            let peer = peer.clone();
            async move { peer.request("tools/list", None).await }
        });
        tokio::task::yield_now().await;
        assert_eq!(
            peer.pending_len(),
            1,
            "request must register before send blocks"
        );

        let McpOutbound::Notification { method, .. } = channels.data_rx.recv().await.unwrap()
        else {
            panic!("expected queue-filling notification");
        };
        assert_eq!(method, "test/fill");
        let first = blocked.await.unwrap().unwrap();
        let McpOutbound::Request { id, method, .. } = channels.data_rx.recv().await.unwrap() else {
            panic!("expected request");
        };
        assert_eq!(method, "tools/list");
        assert_eq!(first.id(), &id);

        let second = peer.request("resources/list", None).await.unwrap();
        let McpOutbound::Request { id: second_id, .. } = channels.data_rx.recv().await.unwrap()
        else {
            panic!("expected request");
        };
        assert_ne!(first.id(), second.id());
        assert_eq!(second.id(), &second_id);

        peer.fail(McpPeerError::TransportClosed).await;
        assert!(matches!(
            first.wait().await,
            Err(McpPeerError::TransportClosed)
        ));
        assert!(matches!(
            second.wait().await,
            Err(McpPeerError::TransportClosed)
        ));
    }

    #[tokio::test]
    async fn concurrent_request_id_allocation_is_unique() {
        let (peer, _channels) =
            McpPeer::with_capacities(Arc::new(RecordingHandler::default()), 64, 64);
        let requests = (0..32)
            .map(|_| {
                let peer = peer.clone();
                tokio::spawn(async move { peer.request("tools/list", None).await.unwrap() })
            })
            .collect::<Vec<_>>();
        let mut handles = Vec::with_capacity(requests.len());
        for request in requests {
            handles.push(request.await.unwrap());
        }
        let ids = handles
            .iter()
            .map(|handle| handle.id().clone())
            .collect::<HashSet<_>>();
        assert_eq!(ids.len(), handles.len());
        assert_eq!(peer.pending_len(), handles.len());
        peer.fail(McpPeerError::TransportClosed).await;
        for handle in handles {
            assert!(matches!(
                handle.wait().await,
                Err(McpPeerError::TransportClosed)
            ));
        }
    }

    #[tokio::test]
    async fn failed_data_publication_removes_request_registration() {
        let (peer, channels) =
            McpPeer::with_capacities(Arc::new(RecordingHandler::default()), 4, 4);
        drop(channels.data_rx);
        assert!(matches!(
            peer.request("tools/list", None).await,
            Err(McpPeerError::TransportClosed)
        ));
        assert_eq!(peer.pending_len(), 0);
    }

    #[tokio::test]
    async fn request_id_allocation_stops_before_wraparound() {
        let (peer, mut channels) =
            McpPeer::with_capacities(Arc::new(RecordingHandler::default()), 4, 4);
        peer.next_id.store(i64::MAX as u64, Ordering::Relaxed);
        let final_id = peer.request("tools/list", None).await.unwrap();
        let McpOutbound::Request { id, .. } = channels.data_rx.recv().await.unwrap() else {
            panic!("expected request");
        };
        assert_eq!(id.number_value(), Some(i64::MAX));
        assert!(matches!(
            peer.request("tools/list", None).await,
            Err(McpPeerError::Protocol(message)) if message == "request id space exhausted"
        ));
        peer.next_id.store(u64::MAX, Ordering::Relaxed);
        for _ in 0..2 {
            assert!(matches!(
                peer.request("tools/list", None).await,
                Err(McpPeerError::Protocol(message)) if message == "request id space exhausted"
            ));
        }
        peer.fail(McpPeerError::TransportClosed).await;
        assert!(matches!(
            final_id.wait().await,
            Err(McpPeerError::TransportClosed)
        ));
    }

    #[tokio::test]
    async fn correlates_success_error_and_numeric_string_compatibility_once() {
        let (peer, mut channels) =
            McpPeer::with_capacities(Arc::new(RecordingHandler::default()), 8, 8);
        let success = peer.request("tools/list", None).await.unwrap();
        let McpOutbound::Request { id, .. } = channels.data_rx.recv().await.unwrap() else {
            panic!("expected request");
        };
        let number = id.number_value().unwrap();
        peer.route(incoming(&format!(
            r#"{{"jsonrpc":"2.0","id":"+{number:03}","result":{{"tools":[]}}}}"#
        )))
        .await
        .unwrap();
        let result = success.wait().await.unwrap();
        assert_eq!(result.get().as_bytes(), br#"{"tools":[]}"#);
        assert_eq!(peer.pending_len(), 0);

        // A duplicate is ignored and cannot re-settle the completed request.
        peer.route(incoming(&format!(
            r#"{{"jsonrpc":"2.0","id":{number},"result":null}}"#
        )))
        .await
        .unwrap();
        assert_eq!(peer.pending_len(), 0);

        let failed = peer.request("unknown", None).await.unwrap();
        let McpOutbound::Request { id, .. } = channels.data_rx.recv().await.unwrap() else {
            panic!("expected request");
        };
        peer.route(incoming(&format!(
            r#"{{"jsonrpc":"2.0","id":{},"error":{{"code":-32601,"message":"missing","data":{{"deep":[1]}}}}}}"#,
            id.number_value().unwrap()
        )))
        .await
        .unwrap();
        let error = failed.wait().await.unwrap_err();
        let McpPeerError::Remote(remote) = error else {
            panic!("expected remote error");
        };
        assert_eq!(remote.code(), -32601);
        assert_eq!(remote.data().unwrap().get().as_bytes(), br#"{"deep":[1]}"#);
    }

    #[tokio::test]
    async fn routes_progress_notifications_and_server_requests_without_dom_materialization() {
        let handler = Arc::new(RecordingHandler::default());
        let (peer, mut channels) = McpPeer::with_capacities(handler.clone(), 8, 8);

        let pending = peer.request("tools/call", None).await.unwrap();
        let McpOutbound::Request { id: origin, .. } = channels.data_rx.recv().await.unwrap() else {
            panic!("expected request");
        };
        peer.route_associated(
            incoming(
                r#"{"jsonrpc":"2.0","method":"notifications/progress","params":{"progressToken":"p","progress":1}}"#,
            ),
            Some(origin),
        )
        .await
        .unwrap();
        peer.route(incoming(
            r#"{"jsonrpc":"2.0","method":"notifications/message","params":{"level":"info","data":{"nested":[1]}}}"#,
        ))
        .await
        .unwrap();
        peer.route(incoming(
            r#"{"jsonrpc":"2.0","id":"roots","method":"roots/list","params":{"opaque":{"nested":[1]}}}"#,
        ))
        .await
        .unwrap();

        let McpOutbound::Response { id, result, .. } =
            tokio::time::timeout(Duration::from_secs(1), channels.control_rx.recv())
                .await
                .unwrap()
                .unwrap()
        else {
            panic!("expected server-request response");
        };
        assert_eq!(id.string_value(), Some("roots"));
        assert_eq!(result.get().as_bytes(), br#"{"roots":[]}"#);
        assert_eq!(handler.progress.lock().unwrap().len(), 1);
        assert_eq!(
            handler.notifications.lock().unwrap().as_slice(),
            ["notifications/message"]
        );
        assert_eq!(handler.requests.lock().unwrap().as_slice(), ["roots/list"]);
        peer.fail(McpPeerError::TransportClosed).await;
        assert!(matches!(
            pending.wait().await,
            Err(McpPeerError::TransportClosed)
        ));
    }

    #[tokio::test]
    async fn server_request_response_keeps_its_transport_origin() {
        let handler = Arc::new(RecordingHandler::default());
        let (peer, mut channels) = McpPeer::with_capacities(handler, 4, 4);
        let origin = McpResponseOrigin::new(
            Some(Arc::from("opening-session")),
            Some("2025-03-26".to_owned()),
        );

        peer.route_transport(
            incoming(r#"{"jsonrpc":"2.0","id":"roots","method":"roots/list","params":{}}"#),
            None,
            Some(origin.clone()),
        )
        .await
        .unwrap();

        let McpOutbound::Response {
            id,
            result,
            origin: Some(response_origin),
        } = tokio::time::timeout(Duration::from_secs(1), channels.control_rx.recv())
            .await
            .unwrap()
            .unwrap()
        else {
            panic!("expected origin-pinned response")
        };
        assert_eq!(id.string_value(), Some("roots"));
        assert_eq!(result.get().as_bytes(), br#"{"roots":[]}"#);
        assert_eq!(response_origin, origin);
    }

    #[tokio::test]
    async fn ordinary_array_notification_params_route_while_subscription_messages_stay_strict() {
        let handler = Arc::new(RecordingHandler::default());
        let (peer, _channels) = McpPeer::with_capacities(handler.clone(), 4, 4);

        peer.route(incoming(
            r#"{"jsonrpc":"2.0","method":"notifications/vendor","params":[]}"#,
        ))
        .await
        .unwrap();
        assert_eq!(
            handler.notifications.lock().unwrap().as_slice(),
            ["notifications/vendor"]
        );

        assert!(matches!(
            peer.route(incoming(
                r#"{"jsonrpc":"2.0","method":"notifications/subscriptions/acknowledged","params":[]}"#,
            ))
            .await,
            Err(McpPeerError::Protocol(_))
        ));
    }

    struct ErrorHandler;

    #[async_trait]
    impl McpPeerHandler for ErrorHandler {
        async fn handle_request(
            &self,
            _request: McpServerRequest,
        ) -> Result<Arc<RawValue>, McpHandlerError> {
            Err(McpHandlerError::new(
                -32602,
                "invalid roots request",
                Some(document(r#"{"opaque":[1]}"#)),
            ))
        }

        async fn handle_progress(&self, _notification: McpNotification) {}

        async fn handle_notification(&self, _notification: McpNotification) {}
    }

    #[tokio::test]
    async fn server_request_handler_errors_publish_on_control_lane() {
        let (peer, mut channels) = McpPeer::with_capacities(Arc::new(ErrorHandler), 4, 4);
        peer.route(incoming(
            r#"{"jsonrpc":"2.0","id":"roots","method":"roots/list","params":{}}"#,
        ))
        .await
        .unwrap();
        let McpOutbound::Error { id, error, .. } =
            tokio::time::timeout(Duration::from_secs(1), channels.control_rx.recv())
                .await
                .unwrap()
                .unwrap()
        else {
            panic!("expected server-request error");
        };
        assert_eq!(id.string_value(), Some("roots"));
        assert_eq!(error.code(), -32602);
        assert_eq!(error.message(), "invalid roots request");
        assert_eq!(error.data().unwrap().get().as_bytes(), br#"{"opaque":[1]}"#);
    }

    struct BlockingHandler {
        cancellation_tx: tokio::sync::mpsc::UnboundedSender<tokio_util::sync::CancellationToken>,
        release: Arc<tokio::sync::Notify>,
    }

    #[async_trait]
    impl McpPeerHandler for BlockingHandler {
        async fn handle_request(
            &self,
            request: McpServerRequest,
        ) -> Result<Arc<RawValue>, McpHandlerError> {
            self.cancellation_tx
                .send(request.cancellation().clone())
                .unwrap();
            self.release.notified().await;
            Ok(document("null"))
        }

        async fn handle_progress(&self, _notification: McpNotification) {}

        async fn handle_notification(&self, _notification: McpNotification) {}
    }

    #[tokio::test]
    async fn duplicate_server_request_does_not_replace_original_cancellation_registration() {
        let (cancellation_tx, mut cancellation_rx) = tokio::sync::mpsc::unbounded_channel();
        let release = Arc::new(tokio::sync::Notify::new());
        let (peer, _channels) = McpPeer::with_capacities(
            Arc::new(BlockingHandler {
                cancellation_tx,
                release: release.clone(),
            }),
            4,
            4,
        );
        let request =
            || incoming(r#"{"jsonrpc":"2.0","id":"same","method":"roots/list","params":{}}"#);
        peer.route(request()).await.unwrap();
        let original = cancellation_rx.recv().await.unwrap();
        assert!(matches!(
            peer.route(request()).await,
            Err(McpPeerError::Protocol(message)) if message == "duplicate inbound request id"
        ));
        let registered = lock(&peer.inbound).values().next().unwrap().clone();
        registered.cancel();
        assert!(
            original.is_cancelled(),
            "duplicate request must not replace the original cancellation token"
        );
        peer.fail(McpPeerError::TransportClosed).await;
        release.notify_waiters();
    }

    #[tokio::test]
    async fn remote_cancellation_aborts_the_matching_inbound_server_request() {
        let (cancellation_tx, mut cancellation_rx) = tokio::sync::mpsc::unbounded_channel();
        let release = Arc::new(tokio::sync::Notify::new());
        let (peer, _channels) = McpPeer::with_capacities(
            Arc::new(BlockingHandler {
                cancellation_tx,
                release: release.clone(),
            }),
            4,
            4,
        );
        peer.route(incoming(
            r#"{"jsonrpc":"2.0","id":7,"method":"roots/list","params":{}}"#,
        ))
        .await
        .unwrap();
        let cancellation = cancellation_rx.recv().await.unwrap();

        peer.route(incoming(
            r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":7,"reason":"caller stopped"}}"#,
        ))
        .await
        .unwrap();

        tokio::time::timeout(Duration::from_secs(1), cancellation.cancelled())
            .await
            .expect("inbound request cancellation was not delivered");
        release.notify_waiters();
    }

    #[tokio::test]
    async fn dropped_request_delivers_cancellation_after_a_full_control_lane_drains() {
        let (peer, mut channels) =
            McpPeer::with_capacities(Arc::new(RecordingHandler::default()), 1, 4);
        peer.control_tx
            .send(McpOutbound::Notification {
                method: "test/control-filler".to_owned(),
                params: None,
            })
            .await
            .unwrap();
        let request = peer.request("tools/list", None).await.unwrap();
        let request_id = request.id().clone();
        channels.data_rx.recv().await.unwrap();

        drop(request);

        let McpOutbound::Notification { method, .. } = channels.control_rx.recv().await.unwrap()
        else {
            panic!("expected control-lane filler");
        };
        assert_eq!(method, "test/control-filler");
        assert_cancel(&mut channels, &request_id, Some("request handle dropped")).await;
    }

    #[tokio::test]
    async fn full_control_lane_bounds_cancellation_dispatch_and_shutdown_releases_waiters() {
        let (peer, mut channels) =
            McpPeer::with_capacities(Arc::new(RecordingHandler::default()), 1, 4);
        peer.control_tx
            .send(McpOutbound::Notification {
                method: "test/control-filler".to_owned(),
                params: None,
            })
            .await
            .unwrap();

        let first = peer.request("tools/list", None).await.unwrap();
        channels.data_rx.recv().await.unwrap();
        drop(first);
        tokio::task::yield_now().await;

        let second = peer.request("resources/list", None).await.unwrap();
        channels.data_rx.recv().await.unwrap();
        drop(second);

        let mut third = tokio::spawn({
            let peer = peer.clone();
            async move { peer.request("prompts/list", None).await }
        });
        let admission = tokio::time::timeout(Duration::from_millis(20), &mut third).await;
        if let Ok(result) = admission {
            drop(result.unwrap());
            peer.fail(McpPeerError::TransportClosed).await;
            panic!("bounded cancellation capacity must backpressure new requests");
        }
        peer.fail(McpPeerError::TransportClosed).await;

        assert!(matches!(
            third.await.unwrap(),
            Err(McpPeerError::TransportClosed)
        ));
    }

    #[tokio::test]
    async fn retire_prevents_a_blocked_request_from_being_published() {
        let (peer, mut channels) =
            McpPeer::with_capacities(Arc::new(RecordingHandler::default()), 4, 1);
        peer.notify("test/fill", None).await.unwrap();
        let request = tokio::spawn({
            let peer = peer.clone();
            async move { peer.request("tools/list", None).await }
        });
        while peer.pending_len() == 0 {
            tokio::task::yield_now().await;
        }

        peer.retire();
        channels.data_rx.recv().await.unwrap();

        assert!(matches!(
            request.await.unwrap(),
            Err(McpPeerError::Cancelled(None))
        ));
        assert_eq!(peer.pending_len(), 0);
        assert!(
            tokio::time::timeout(Duration::from_millis(20), channels.data_rx.recv())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn retire_prevents_a_blocked_subscription_from_being_published() {
        let (peer, mut channels) =
            McpPeer::with_capacities(Arc::new(RecordingHandler::default()), 4, 1);
        peer.notify("test/fill", None).await.unwrap();
        let subscription = tokio::spawn({
            let peer = peer.clone();
            async move {
                peer.begin_subscription(
                    McpSubscriptionFilter::default(),
                    NonZeroUsize::new(1).unwrap(),
                )
                .await
            }
        });
        while peer.pending_len() == 0 {
            tokio::task::yield_now().await;
        }

        peer.retire();
        channels.data_rx.recv().await.unwrap();

        assert!(matches!(
            subscription.await.unwrap(),
            Err(McpPeerError::Cancelled(None))
        ));
        assert_eq!(peer.pending_len(), 0);
        assert!(
            tokio::time::timeout(Duration::from_millis(20), channels.data_rx.recv())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn retire_prevents_a_blocked_notification_from_being_published() {
        let (peer, mut channels) =
            McpPeer::with_capacities(Arc::new(RecordingHandler::default()), 4, 1);
        peer.notify("test/fill", None).await.unwrap();
        let notification = tokio::spawn({
            let peer = peer.clone();
            async move { peer.notify("notifications/test", None).await }
        });
        tokio::time::sleep(Duration::from_millis(10)).await;

        peer.retire();
        channels.data_rx.recv().await.unwrap();

        assert!(matches!(
            notification.await.unwrap(),
            Err(McpPeerError::Cancelled(None))
        ));
        assert!(
            tokio::time::timeout(Duration::from_millis(20), channels.data_rx.recv())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn explicit_drop_timeout_remote_cancel_and_transport_failure_settle_once() {
        let (peer, mut channels) =
            McpPeer::with_capacities(Arc::new(RecordingHandler::default()), 16, 16);

        let explicit = peer.request("tools/list", None).await.unwrap();
        let explicit_id = explicit.id().clone();
        channels.data_rx.recv().await.unwrap();
        explicit.cancel(Some("stop".to_owned())).await.unwrap();
        assert_cancel(&mut channels, &explicit_id, Some("stop")).await;

        let dropped = peer.request("resources/list", None).await.unwrap();
        let dropped_id = dropped.id().clone();
        channels.data_rx.recv().await.unwrap();
        drop(dropped);
        assert_cancel(&mut channels, &dropped_id, Some("request handle dropped")).await;

        let timed = peer.request("prompts/list", None).await.unwrap();
        let timed_id = timed.id().clone();
        channels.data_rx.recv().await.unwrap();
        assert!(matches!(
            timed.wait_with_timeout(Duration::from_millis(1)).await,
            Err(McpPeerError::Timeout)
        ));
        assert_cancel(&mut channels, &timed_id, Some("request timed out")).await;

        let remote = peer.request("tools/call", None).await.unwrap();
        let remote_id = remote.id().clone();
        channels.data_rx.recv().await.unwrap();
        peer.route(incoming(&format!(
            r#"{{"jsonrpc":"2.0","method":"notifications/cancelled","params":{{"requestId":{},"reason":"server stop"}}}}"#,
            remote_id.number_value().unwrap()
        )))
        .await
        .unwrap();
        assert!(matches!(
            remote.wait().await,
            Err(McpPeerError::Cancelled(Some(reason))) if reason == "server stop"
        ));

        let closed = peer.request("resources/read", None).await.unwrap();
        channels.data_rx.recv().await.unwrap();
        peer.fail(McpPeerError::TransportClosed).await;
        peer.fail(McpPeerError::Transport("later".to_owned())).await;
        assert!(matches!(
            closed.wait().await,
            Err(McpPeerError::TransportClosed)
        ));
        assert_eq!(peer.pending_len(), 0);
        assert!(peer.is_closed());
    }

    #[tokio::test]
    async fn drop_and_timeout_revoke_transport_dispatch_authority() {
        let (peer, mut channels) =
            McpPeer::with_capacities(Arc::new(RecordingHandler::default()), 8, 8);

        let dropped = peer.request("tools/list", None).await.unwrap();
        let dropped_id = dropped.id().clone();
        let McpOutbound::Request {
            dispatch: dropped_dispatch,
            ..
        } = channels.data_rx.recv().await.unwrap()
        else {
            panic!("expected request");
        };
        drop(dropped);
        assert!(dropped_dispatch.is_cancelled());
        assert_cancel(&mut channels, &dropped_id, Some("request handle dropped")).await;

        let timed = peer.request("resources/list", None).await.unwrap();
        let timed_id = timed.id().clone();
        let McpOutbound::Request {
            dispatch: timed_dispatch,
            ..
        } = channels.data_rx.recv().await.unwrap()
        else {
            panic!("expected request");
        };
        assert!(matches!(
            timed.wait_with_timeout(Duration::from_millis(1)).await,
            Err(McpPeerError::Timeout)
        ));
        assert!(timed_dispatch.is_cancelled());
        assert_cancel(&mut channels, &timed_id, Some("request timed out")).await;
    }

    async fn assert_cancel(
        channels: &mut McpPeerChannels,
        expected_id: &McpRequestId,
        expected_reason: Option<&str>,
    ) {
        let McpOutbound::Notification { method, params } =
            tokio::time::timeout(Duration::from_secs(1), channels.control_rx.recv())
                .await
                .unwrap()
                .unwrap()
        else {
            panic!("expected cancellation notification");
        };
        assert_eq!(method, "notifications/cancelled");
        let params = params.unwrap();
        let raw = std::str::from_utf8(params.get().as_bytes()).unwrap();
        assert!(raw.contains(std::str::from_utf8(expected_id.as_bytes()).unwrap()));
        if let Some(reason) = expected_reason {
            assert!(raw.contains(reason));
        }
    }

    #[test]
    fn peer_foundation_does_not_reintroduce_recursive_protocol_ownership() {
        let source = include_str!("peer.rs")
            .split("#[cfg(test)]")
            .next()
            .unwrap();
        for forbidden in ["rmcp::", "serde_json::Value", "serde_json::value::Value"] {
            assert!(
                !source.contains(forbidden),
                "forbidden peer dependency: {forbidden}"
            );
        }
        assert_eq!(NonZeroUsize::new(1).unwrap().get(), 1);
    }
}
