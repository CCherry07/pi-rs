use serde_json::value::RawValue;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine;
use futures::StreamExt;
use http::{HeaderName, HeaderValue};
use pi_core::json::JsonKind;
use tokio::sync::{Mutex as AsyncMutex, mpsc, watch};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::http_client::{
    ByteDeleteRequest, BytePostRequest, ByteStreamRequest, HttpBackendError, HttpMetadata,
    RawHttpClient, RawHttpError, RawPostResponse,
};
use crate::peer::{
    InboundAdmission, McpHandlerError, McpHttpFailure, McpOutbound, McpPeerChannels, McpPeerError,
    McpResponseOrigin,
};
use crate::protocol::{McpIncoming, McpProtocolCodec, McpProtocolError, McpRequestId};

pub(crate) use super::http_auth::HttpAuth;
use super::http_auth::{AnonymousAuth, AuthAcquisition, OAuthAuth, ProviderAuth, StaticAuth};
use super::{McpTransportIncoming, encode_outbound};

const DEFAULT_MAX_CONCURRENT_REQUESTS: usize = 16;
const DEFAULT_CONTROL_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_STREAM_RETRIES: usize = 5;
const MAX_STREAM_RETRY_DELAY: Duration = Duration::from_secs(30);

type HttpDiagnosticSink = Arc<dyn Fn(&McpProtocolError) + Send + Sync>;
type ResponseTail = Pin<Box<dyn Future<Output = Result<(), McpPeerError>> + Send>>;

#[derive(Default)]
struct HttpState {
    session: Option<Arc<str>>,
    protocol: Option<String>,
    cleanup_token: Option<String>,
    common_started: bool,
    next_sequence: u64,
    metadata_sequence: u64,
    tool_headers: ToolHeaderCache,
    retired: bool,
}

struct PreparedDispatch {
    sequence: u64,
    session: Option<Arc<str>>,
    protocol: Option<String>,
    token: Option<String>,
    auth: AuthAcquisition,
    tool_headers: ToolHeaderCache,
}

#[derive(Clone, Default)]
struct ToolHeaderCache(HashMap<String, Vec<ParamHeaderRule>>);

#[derive(Clone)]
struct ParamHeaderRule {
    property: String,
    header: HeaderName,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CommonStreamState {
    session: Option<Arc<str>>,
    protocol: Option<String>,
}

#[derive(Default)]
struct CommonStreamCursor {
    id: Option<String>,
    retry: Option<Duration>,
    received: bool,
}

impl CommonStreamCursor {
    fn observe(&mut self, event: &sse_stream::Sse) {
        if let Some(id) = event.id.as_ref().filter(|id| !id.contains('\0')) {
            self.id = Some(id.clone());
        }
        if let Some(retry) = event.retry {
            self.retry = Some(Duration::from_millis(retry));
        }
        self.received = true;
    }

    fn delay(&self, attempt: usize) -> Duration {
        self.retry
            .unwrap_or_else(|| Duration::from_secs(1 << attempt.min(5)).min(MAX_STREAM_RETRY_DELAY))
    }
}

pub(crate) struct HttpTransport {
    uri: Arc<str>,
    headers: HashMap<HeaderName, HeaderValue>,
    max_event_bytes: usize,
    max_concurrent_requests: usize,
    control_request_timeout: Duration,
    auth: Arc<dyn HttpAuth>,
    client: RawHttpClient,
    diagnostics: Option<HttpDiagnosticSink>,
}

impl HttpTransport {
    pub(crate) fn new(uri: Arc<str>) -> Self {
        Self {
            uri,
            headers: HashMap::new(),
            max_event_bytes: 16 * 1024 * 1024,
            max_concurrent_requests: DEFAULT_MAX_CONCURRENT_REQUESTS,
            control_request_timeout: DEFAULT_CONTROL_REQUEST_TIMEOUT,
            auth: Arc::new(AnonymousAuth),
            client: RawHttpClient::new(),
            diagnostics: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_auth(mut self, auth: Arc<dyn HttpAuth>) -> Self {
        self.auth = auth;
        self
    }

    pub(crate) fn with_headers(mut self, headers: HashMap<HeaderName, HeaderValue>) -> Self {
        self.headers = headers;
        self
    }

    #[cfg(test)]
    pub(crate) fn with_max_event_bytes(mut self, max_event_bytes: usize) -> Self {
        assert!(max_event_bytes > 0, "MCP HTTP event limit must be non-zero");
        self.max_event_bytes = max_event_bytes;
        self
    }

    pub(crate) fn with_static_auth(mut self) -> Self {
        self.auth = Arc::new(StaticAuth);
        self
    }

    pub(crate) fn with_provider_auth(
        mut self,
        provider: String,
        resolver: Arc<dyn crate::auth::McpProviderTokenResolver>,
    ) -> Self {
        self.auth = Arc::new(ProviderAuth::new(provider, resolver));
        self
    }

    pub(crate) fn with_oauth_auth(mut self, client: crate::auth::refresh::OAuthHttpClient) -> Self {
        self.auth = Arc::new(OAuthAuth::new(client));
        self
    }

    #[cfg(test)]
    pub(crate) fn with_diagnostics(mut self, diagnostics: HttpDiagnosticSink) -> Self {
        self.diagnostics = Some(diagnostics);
        self
    }

    #[cfg(test)]
    pub(crate) fn with_max_concurrent_requests(mut self, max_concurrent_requests: usize) -> Self {
        assert!(
            max_concurrent_requests > 0,
            "MCP HTTP request limit must be non-zero"
        );
        self.max_concurrent_requests = max_concurrent_requests;
        self
    }

    pub(crate) async fn run(
        self,
        mut channels: McpPeerChannels,
        inbound: mpsc::Sender<McpTransportIncoming>,
        cancellation: CancellationToken,
    ) -> Result<(), McpPeerError> {
        let (common, mut common_changes) = watch::channel(None);
        let (tail_tx, mut tail_rx) = mpsc::unbounded_channel();
        let max_concurrent_requests = self.max_concurrent_requests;
        let shared = Arc::new(HttpShared {
            uri: self.uri,
            headers: self.headers,
            max_event_bytes: self.max_event_bytes,
            control_request_timeout: self.control_request_timeout,
            auth: self.auth,
            client: self.client,
            diagnostics: self.diagnostics,
            state: Arc::new(Mutex::new(HttpState::default())),
            control: AsyncMutex::new(()),
            common,
            tail_tx,
            inbound,
            cancellation: cancellation.clone(),
        });
        let mut controls = JoinSet::new();
        let mut init_notify = JoinSet::new();
        let mut sends = JoinSet::new();
        let mut streams = JoinSet::new();
        let mut tails = JoinSet::new();
        let mut terminal = None;
        loop {
            tokio::select! {
                biased;
                () = cancellation.cancelled() => break,
                changed = common_changes.changed() => {
                    if changed.is_err() {
                        break;
                    }
                    streams.abort_all();
                    while streams.join_next().await.is_some() {}
                    let opening = common_changes.borrow_and_update().clone();
                    if let Some(opening) = opening {
                        let shared = shared.clone();
                        streams.spawn(async move { shared.drain_common(opening).await });
                        tokio::task::yield_now().await;
                    }
                }
                result = init_notify.join_next(), if !init_notify.is_empty() => {
                    if let Some(error) = task_error(result, "HTTP send task failed") {
                        terminal = Some(error);
                        break;
                    }
                }
                result = streams.join_next(), if !streams.is_empty() => {
                    match result {
                        Some(Ok(Ok(()))) => {},
                        Some(Ok(Err(error))) => {
                            terminal = Some(error);
                            break;
                        }
                        Some(Err(error)) if !error.is_cancelled() => {
                            terminal = Some(McpPeerError::Transport(format!("HTTP stream task failed: {error}")));
                            break;
                        }
                        Some(Err(_)) | None => {},
                    }
                }
                tail = tail_rx.recv() => {
                    if let Some(tail) = tail {
                        tails.spawn(tail);
                    }
                }
                result = tails.join_next(), if !tails.is_empty() => {
                    if let Some(error) = task_error(result, "HTTP response-tail task failed") {
                        terminal = Some(error);
                        break;
                    }
                }
                result = controls.join_next(), if !controls.is_empty() => {
                    if let Some(error) = task_error(result, "HTTP control task failed") {
                        terminal = Some(error);
                        break;
                    }
                }
                result = sends.join_next(), if !sends.is_empty() => {
                    if let Some(error) = task_error(result, "HTTP send task failed") {
                        terminal = Some(error);
                        break;
                    }
                }
                outbound = channels.control_rx.recv(), if controls.is_empty() => {
                    let Some(outbound) = outbound else { break };
                    let shared = shared.clone();
                    controls.spawn(async move {
                        let Some(_control) = shared.control_guard(None).await else {
                            return Ok(());
                        };
                        tokio::time::timeout(
                            shared.control_request_timeout,
                            shared.dispatch_outbound(outbound),
                        )
                        .await
                        .map_err(|_| McpPeerError::Transport("MCP control request timed out".into()))?
                    });
                }
                outbound = channels.data_rx.recv(), if init_notify.is_empty() && sends.len() < max_concurrent_requests => {
                    let Some(outbound) = outbound else { break };
                    if matches!(&outbound, McpOutbound::Notification { method, .. } if method == "notifications/initialized") {
                        let shared = shared.clone();
                        init_notify.spawn(async move { shared.dispatch_outbound(outbound).await });
                        continue;
                    }
                    let request = match &outbound {
                        McpOutbound::Request { id, .. } => Some(id.clone()),
                        _ => None,
                    };
                    let shared = shared.clone();
                    sends.spawn(async move {
                        match shared.dispatch_outbound(outbound).await {
                            Err(error) if request.is_some() => {
                                shared
                                    .fail_request(request.expect("checked request"), error)
                                    .await
                            }
                            result => result,
                        }
                    });
                }
            }
        }
        cancellation.cancel();
        if let Ok(mut state) = shared.state.lock() {
            state.retired = true;
        }
        controls.abort_all();
        init_notify.abort_all();
        sends.abort_all();
        streams.abort_all();
        tails.abort_all();
        while controls.join_next().await.is_some() {}
        while init_notify.join_next().await.is_some() {}
        while sends.join_next().await.is_some() {}
        while streams.join_next().await.is_some() {}
        while tails.join_next().await.is_some() {}
        shared.auth.settle().await;
        shared.cleanup().await;
        terminal.map_or(Ok(()), Err)
    }
}

fn task_error(
    result: Option<Result<Result<(), McpPeerError>, tokio::task::JoinError>>,
    join_context: &str,
) -> Option<McpPeerError> {
    match result {
        Some(Ok(Ok(()))) | None => None,
        Some(Ok(Err(error))) => Some(error),
        Some(Err(error)) => Some(McpPeerError::Transport(format!("{join_context}: {error}"))),
    }
}

struct HttpShared {
    uri: Arc<str>,
    headers: HashMap<HeaderName, HeaderValue>,
    max_event_bytes: usize,
    control_request_timeout: Duration,
    auth: Arc<dyn HttpAuth>,
    client: RawHttpClient,
    state: Arc<Mutex<HttpState>>,
    control: AsyncMutex<()>,
    common: watch::Sender<Option<CommonStreamState>>,
    tail_tx: mpsc::UnboundedSender<ResponseTail>,
    inbound: mpsc::Sender<McpTransportIncoming>,
    cancellation: CancellationToken,
    diagnostics: Option<HttpDiagnosticSink>,
}

impl HttpShared {
    async fn dispatch_outbound(
        self: &Arc<Self>,
        outbound: McpOutbound,
    ) -> Result<(), McpPeerError> {
        let (associated, dispatch, recovery, method, response_origin) = match &outbound {
            McpOutbound::Request {
                id,
                method,
                dispatch,
                recovery,
                ..
            } => (
                Some(id.clone()),
                Some(dispatch.clone()),
                recovery.clone(),
                Some(method.as_str()),
                None,
            ),
            McpOutbound::Notification { method, .. } => {
                (None, None, None, Some(method.as_str()), None)
            }
            McpOutbound::Response { origin, .. } | McpOutbound::Error { origin, .. } => {
                (None, None, None, None, origin.clone())
            }
        };
        if dispatch
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
        {
            return Ok(());
        }
        let body = encode_outbound(&outbound)?;
        let mut replayed = false;
        loop {
            let Some(acquisition) = self.acquire_auth(dispatch.as_ref()).await? else {
                return Ok(());
            };
            self.record_cleanup_token(acquisition.token());
            let mut prepared = self.prepare_dispatch(acquisition);
            if let Some(origin) = &response_origin {
                prepared.session = origin.session().cloned();
                prepared.protocol = origin.protocol().map(str::to_owned);
            }
            let headers = protocol_headers(
                self.headers.clone(),
                prepared.protocol.as_deref(),
                Some(&outbound),
                &prepared.tool_headers,
            );
            let state = self.state.clone();
            let common = self.common.clone();
            let sequence = prepared.sequence;
            let post = self.client.post(BytePostRequest {
                uri: self.uri.clone(),
                body: body.clone(),
                session: prepared.session.clone(),
                token: prepared.token.clone(),
                headers,
                max_event_bytes: self.max_event_bytes,
                requires_reply: associated.is_some(),
                discover_unattached: method == Some("server/discover"),
                metadata_observer: Some(Arc::new(move |metadata| {
                    capture_metadata(&state, &common, sequence, metadata);
                })),
            });
            let response = if let Some(dispatch) = dispatch.as_ref() {
                tokio::select! {
                    biased;
                    () = dispatch.cancelled() => return Ok(()),
                    () = self.cancellation.cancelled() => return Ok(()),
                    response = post => response,
                }
            } else {
                tokio::select! {
                    biased;
                    () = self.cancellation.cancelled() => return Ok(()),
                    response = post => response,
                }
            };
            match response {
                Ok(response) => {
                    self.deliver_response(
                        response,
                        associated.clone(),
                        dispatch.as_ref(),
                        method,
                        McpResponseOrigin::new(prepared.session, prepared.protocol),
                    )
                    .await?;
                    return Ok(());
                }
                Err(RawHttpError::Backend(error)) if !replayed && auth_recoverable(&error) => {
                    if recovery
                        .as_ref()
                        .is_some_and(|recovery| !recovery.try_spend())
                    {
                        return Err(map_backend_error_for_auth(error, self.auth.as_ref()));
                    }
                    if dispatch
                        .as_ref()
                        .is_some_and(CancellationToken::is_cancelled)
                    {
                        return Ok(());
                    }
                    let Some(recovered) =
                        self.react_auth(&prepared.auth, dispatch.as_ref()).await?
                    else {
                        return Ok(());
                    };
                    if !recovered {
                        return Err(map_backend_error_for_auth(error, self.auth.as_ref()));
                    }
                    if dispatch
                        .as_ref()
                        .is_some_and(CancellationToken::is_cancelled)
                    {
                        return Ok(());
                    }
                    replayed = true;
                }
                Err(error) => {
                    return Err(map_raw_error(error, self.auth.as_ref()));
                }
            }
        }
    }

    async fn deliver_response(
        self: &Arc<Self>,
        response: RawPostResponse,
        associated: Option<McpRequestId>,
        dispatch: Option<&CancellationToken>,
        method: Option<&str>,
        opening_origin: McpResponseOrigin,
    ) -> Result<(), McpPeerError> {
        match response {
            RawPostResponse::Accepted => {
                if method == Some("notifications/initialized") {
                    self.start_common();
                }
            }
            RawPostResponse::Json(message, metadata) => {
                let origin = response_origin(&opening_origin, &metadata);
                self.admit_incoming(*message, associated, dispatch, Some(origin), method)
                    .await?;
            }
            RawPostResponse::Sse(mut stream, metadata) => {
                let origin = response_origin(&opening_origin, &metadata);
                let Some(request) = associated else {
                    let shared = self.clone();
                    let method = method.map(str::to_owned);
                    self.tail_tx
                        .send(Box::pin(async move {
                            while let Some(event) = stream.next().await {
                                let event = event.map_err(|error| {
                                    McpPeerError::Transport(format!("MCP SSE failed: {error}"))
                                })?;
                                if let Some(message) = shared.decode_sse_message(event) {
                                    shared
                                        .admit_incoming(
                                            message,
                                            None,
                                            None,
                                            Some(origin.clone()),
                                            method.as_deref(),
                                        )
                                        .await?;
                                }
                            }
                            Ok(())
                        }))
                        .map_err(|_| McpPeerError::TransportClosed)?;
                    return Ok(());
                };
                let shared = self.clone();
                let dispatch = dispatch.cloned();
                let method = method.map(str::to_owned);
                let failed_request = request.clone();
                self.tail_tx
                    .send(Box::pin(async move {
                        let result = shared
                            .deliver_response_stream(
                                stream,
                                request,
                                dispatch.as_ref(),
                                method.as_deref(),
                                origin,
                            )
                            .await;
                        match result {
                            Err(error) => shared.fail_request(failed_request, error).await,
                            Ok(()) => Ok(()),
                        }
                    }))
                    .map_err(|_| McpPeerError::TransportClosed)?;
            }
        }
        Ok(())
    }

    async fn deliver_response_stream(
        self: &Arc<Self>,
        initial: crate::http_client::RawHttpStream,
        request: McpRequestId,
        dispatch: Option<&CancellationToken>,
        method: Option<&str>,
        mut opening_origin: McpResponseOrigin,
    ) -> Result<(), McpPeerError> {
        let mut cursor = CommonStreamCursor::default();
        let mut attempt = 0;
        let mut stream = Some(initial);
        let mut failure = None;
        let mut completed = false;
        loop {
            if let Some(mut body) = stream.take() {
                loop {
                    let next = if !completed {
                        if let Some(dispatch) = dispatch {
                            tokio::select! {
                                biased;
                                () = dispatch.cancelled() => return Ok(()),
                                () = self.cancellation.cancelled() => return Ok(()),
                                event = body.next() => event,
                            }
                        } else {
                            body.next().await
                        }
                    } else {
                        tokio::select! {
                            biased;
                            () = self.cancellation.cancelled() => return Ok(()),
                            event = body.next() => event,
                        }
                    };
                    let Some(event) = next else {
                        break;
                    };
                    let event = match event {
                        Ok(event) => event,
                        Err(error) => {
                            failure = Some(StreamFailure::body(error));
                            break;
                        }
                    };
                    cursor.observe(&event);
                    let Some(message) = self.decode_sse_message(event) else {
                        continue;
                    };
                    if method == Some("initialize")
                        && let McpIncoming::Request {
                            id,
                            method: ping_method,
                            ..
                        } = &message
                        && ping_method == "ping"
                    {
                        self.post_setup_response(id.clone(), opening_origin.clone(), dispatch)
                            .await?;
                        continue;
                    }
                    let answered = message_answers(&message, &request);
                    let admission = self
                        .admit_incoming(
                            message,
                            Some(request.clone()),
                            (!completed).then_some(dispatch).flatten(),
                            Some(opening_origin.clone()),
                            method,
                        )
                        .await?;
                    if answered {
                        match admission {
                            InboundAdmission::CorrelatedCompletion => completed = true,
                            InboundAdmission::Dropped => return Ok(()),
                            InboundAdmission::Published => {}
                        }
                    }
                }
            }
            if completed {
                return Ok(());
            }
            if dispatch.is_some_and(CancellationToken::is_cancelled)
                || self.cancellation.is_cancelled()
            {
                return Ok(());
            }
            if failure.as_ref().is_some_and(|failure| !failure.retryable)
                || cursor.id.is_none()
                || attempt >= MAX_STREAM_RETRIES
            {
                let reason = failure
                    .map(|failure| failure.message)
                    .unwrap_or_else(|| "stream ended without a response".to_owned());
                return self.fail_response_stream(request, dispatch, reason).await;
            }
            if cursor.received {
                attempt = 0;
            }
            cursor.received = false;
            if !self.wait_to_retry(cursor.delay(attempt)).await {
                return Ok(());
            }
            attempt += 1;
            let Some(prepared) = self.prepare_stream_dispatch(dispatch).await? else {
                return Ok(());
            };
            match self
                .open_stream(
                    prepared,
                    opening_origin.protocol().map(str::to_owned),
                    cursor.id.clone(),
                    dispatch,
                )
                .await
            {
                Ok(StreamOpening::Body { body, origin }) => {
                    stream = Some(body);
                    opening_origin = origin;
                    failure = None;
                }
                Ok(StreamOpening::Unsupported) => {
                    failure = Some(StreamFailure::permanent(
                        "MCP response stream cannot be resumed".to_owned(),
                    ));
                }
                Err(StreamOpenError::Cancelled) => return Ok(()),
                Err(error) => failure = Some(StreamFailure::opening(error)),
            }
        }
    }

    async fn drain_common(&self, opening: CommonStreamState) -> Result<(), McpPeerError> {
        let mut cursor = CommonStreamCursor::default();
        let mut attempt = 0;
        loop {
            let prepared = self
                .prepare_stream_dispatch(None)
                .await?
                .expect("common streams have no request cancellation");
            let opening_result = self
                .open_stream(
                    PreparedDispatch {
                        session: opening.session.clone(),
                        protocol: opening.protocol.clone(),
                        ..prepared
                    },
                    opening.protocol.clone(),
                    cursor.id.clone(),
                    None,
                )
                .await;
            let mut failure = match opening_result {
                Ok(StreamOpening::Unsupported) => {
                    if let Ok(mut state) = self.state.lock() {
                        state.common_started = false;
                    }
                    return Ok(());
                }
                Ok(StreamOpening::Body { mut body, origin }) => {
                    let opened = tokio::time::Instant::now();
                    let mut failure = None;
                    while let Some(event) = body.next().await {
                        let event = match event {
                            Ok(event) => event,
                            Err(error) => {
                                failure = Some(StreamFailure::body(error));
                                break;
                            }
                        };
                        cursor.observe(&event);
                        if let Some(message) = self.decode_sse_message(event) {
                            self.send_incoming(message, None, None, Some(origin.clone()))
                                .await?;
                        }
                    }
                    if cursor.received || opened.elapsed() > MAX_STREAM_RETRY_DELAY {
                        attempt = 0;
                    }
                    failure
                }
                Err(StreamOpenError::Cancelled) => return Ok(()),
                Err(error) => Some(StreamFailure::opening(error)),
            };
            if let Some(error) = failure.take()
                && !error.retryable
            {
                if let Ok(mut state) = self.state.lock() {
                    state.common_started = false;
                }
                return Ok(());
            }
            cursor.received = false;
            if attempt >= MAX_STREAM_RETRIES {
                if let Ok(mut state) = self.state.lock() {
                    state.common_started = false;
                }
                return Ok(());
            }
            if !self.wait_to_retry(cursor.delay(attempt)).await {
                return Ok(());
            }
            attempt += 1;
        }
    }

    async fn prepare_stream_dispatch(
        &self,
        dispatch: Option<&CancellationToken>,
    ) -> Result<Option<PreparedDispatch>, McpPeerError> {
        let Some(acquisition) = self.acquire_auth(dispatch).await? else {
            return Ok(None);
        };
        self.record_cleanup_token(acquisition.token());
        Ok(Some(self.prepare_dispatch(acquisition)))
    }

    async fn open_stream(
        &self,
        prepared: PreparedDispatch,
        protocol: Option<String>,
        cursor: Option<String>,
        request_dispatch: Option<&CancellationToken>,
    ) -> Result<StreamOpening, StreamOpenError> {
        let mut replayed = false;
        let mut prepared = Some(prepared);
        loop {
            if request_dispatch.is_some_and(CancellationToken::is_cancelled) {
                return Err(StreamOpenError::Cancelled);
            }
            let opening = prepared
                .take()
                .ok_or_else(|| StreamOpenError::Peer(McpPeerError::TransportClosed))?;
            let state = self.state.clone();
            let common = self.common.clone();
            let sequence = opening.sequence;
            let open = self.client.open_stream(ByteStreamRequest {
                uri: self.uri.clone(),
                session: opening.session.clone(),
                cursor: cursor.clone(),
                token: opening.token,
                headers: protocol_headers(
                    self.headers.clone(),
                    protocol.as_deref(),
                    None,
                    &opening.tool_headers,
                ),
                max_event_bytes: self.max_event_bytes,
                metadata_observer: Some(Arc::new(move |metadata| {
                    capture_metadata(&state, &common, sequence, metadata);
                })),
            });
            let response = if let Some(request_dispatch) = request_dispatch {
                tokio::select! {
                    biased;
                    () = request_dispatch.cancelled() => return Err(StreamOpenError::Cancelled),
                    () = self.cancellation.cancelled() => return Err(StreamOpenError::Cancelled),
                    response = open => response,
                }
            } else {
                tokio::select! {
                    biased;
                    () = self.cancellation.cancelled() => return Err(StreamOpenError::Cancelled),
                    response = open => response,
                }
            };
            match response {
                Err(RawHttpError::Backend(error)) if !replayed && auth_recoverable(&error) => {
                    let recovered = self
                        .react_auth(&opening.auth, request_dispatch)
                        .await
                        .map_err(StreamOpenError::Peer)?;
                    let Some(recovered) = recovered else {
                        return Err(StreamOpenError::Cancelled);
                    };
                    if !recovered {
                        return Err(StreamOpenError::Raw(RawHttpError::Backend(error)));
                    }
                    let acquisition = self
                        .acquire_auth(request_dispatch)
                        .await
                        .map_err(StreamOpenError::Peer)?
                        .ok_or(StreamOpenError::Cancelled)?;
                    self.record_cleanup_token(acquisition.token());
                    prepared = Some(self.prepare_dispatch(acquisition));
                    replayed = true;
                }
                Err(RawHttpError::Backend(HttpBackendError::Status { status, .. }))
                    if status == http::StatusCode::METHOD_NOT_ALLOWED =>
                {
                    return Ok(StreamOpening::Unsupported);
                }
                Ok(response) => {
                    let session = response
                        .metadata
                        .session
                        .as_deref()
                        .map(Arc::<str>::from)
                        .or(opening.session);
                    return Ok(StreamOpening::Body {
                        body: response.body,
                        origin: McpResponseOrigin::new(session, protocol),
                    });
                }
                Err(error) => return Err(StreamOpenError::Raw(error)),
            }
        }
    }

    async fn wait_to_retry(&self, delay: Duration) -> bool {
        tokio::select! {
            biased;
            () = self.cancellation.cancelled() => false,
            () = tokio::time::sleep(delay) => true,
        }
    }

    async fn fail_response_stream(
        &self,
        request: McpRequestId,
        authority: Option<&CancellationToken>,
        reason: String,
    ) -> Result<(), McpPeerError> {
        let encoded = encode_outbound(&McpOutbound::Error {
            id: request.clone(),
            error: McpHandlerError::new(
                -32603,
                format!("MCP response stream failed: {reason}"),
                None,
            ),
            origin: None,
        })?;
        let message = McpProtocolCodec::standard()
            .decode(encoded.as_ref().to_vec())
            .map_err(|error| McpPeerError::Protocol(error.to_string()))?;
        self.send_incoming(message, Some(request), authority, None)
            .await
            .map(drop)
    }

    async fn post_setup_response(
        &self,
        id: McpRequestId,
        origin: McpResponseOrigin,
        authority: Option<&CancellationToken>,
    ) -> Result<(), McpPeerError> {
        let Some(_control) = self.control_guard(authority).await else {
            return Ok(());
        };
        let body = encode_outbound(&McpOutbound::Response {
            id,
            result: empty_result()?,
            origin: Some(origin.clone()),
        })?;
        let mut replayed = false;
        loop {
            let Some(acquisition) = self.acquire_auth(authority).await? else {
                return Ok(());
            };
            self.record_cleanup_token(acquisition.token());
            let mut prepared = self.prepare_dispatch(acquisition);
            prepared.session = origin.session().cloned();
            prepared.protocol = origin.protocol().map(str::to_owned);
            let post = tokio::time::timeout(
                self.control_request_timeout,
                self.client.post(BytePostRequest {
                    uri: self.uri.clone(),
                    body: body.clone(),
                    session: prepared.session,
                    token: prepared.token,
                    headers: protocol_headers(
                        self.headers.clone(),
                        prepared.protocol.as_deref(),
                        None,
                        &prepared.tool_headers,
                    ),
                    max_event_bytes: self.max_event_bytes,
                    requires_reply: false,
                    discover_unattached: false,
                    metadata_observer: None,
                }),
            );
            let response = if let Some(authority) = authority {
                tokio::select! {
                    biased;
                    () = authority.cancelled() => return Ok(()),
                    () = self.cancellation.cancelled() => return Ok(()),
                    response = post => response.map_err(|_| McpPeerError::Transport("MCP control request timed out".into()))?,
                }
            } else {
                tokio::select! {
                    biased;
                    () = self.cancellation.cancelled() => return Ok(()),
                    response = post => response.map_err(|_| McpPeerError::Transport("MCP control request timed out".into()))?,
                }
            };
            match response {
                Ok(_) => return Ok(()),
                Err(RawHttpError::Backend(error)) if !replayed && auth_recoverable(&error) => {
                    let Some(recovered) = self.react_auth(&prepared.auth, authority).await? else {
                        return Ok(());
                    };
                    if !recovered {
                        return Err(map_backend_error_for_auth(error, self.auth.as_ref()));
                    }
                    replayed = true;
                }
                Err(error) => {
                    return Err(map_raw_error(error, self.auth.as_ref()));
                }
            }
        }
    }

    fn decode_sse_message(&self, event: sse_stream::Sse) -> Option<McpIncoming> {
        let data = event.data?;
        if data.trim().is_empty() || event.event.as_deref().is_some_and(|kind| kind != "message") {
            return None;
        }
        match McpProtocolCodec::standard().decode(data.into_bytes()) {
            Ok(message) => Some(message),
            Err(error) => {
                if let Some(diagnostics) = &self.diagnostics {
                    diagnostics(&error);
                }
                None
            }
        }
    }

    async fn send_incoming(
        &self,
        message: McpIncoming,
        associated: Option<McpRequestId>,
        authority: Option<&CancellationToken>,
        origin: Option<McpResponseOrigin>,
    ) -> Result<InboundAdmission, McpPeerError> {
        let (admission_tx, admission_rx) = tokio::sync::oneshot::channel();
        let incoming = McpTransportIncoming::Message {
            message,
            associated_request: associated,
            authority: authority.cloned(),
            admission: Some(admission_tx),
            origin,
        };
        if authority.is_some_and(CancellationToken::is_cancelled) {
            return Ok(InboundAdmission::Dropped);
        }
        tokio::select! {
            biased;
            () = self.cancellation.cancelled() => return Ok(InboundAdmission::Dropped),
            () = async {
                if let Some(authority) = authority {
                    authority.cancelled().await;
                }
            }, if authority.is_some() => return Ok(InboundAdmission::Dropped),
            result = self.inbound.send(incoming) => {
                result.map_err(|_| McpPeerError::TransportClosed)?;
            }
        }
        tokio::select! {
            biased;
            result = admission_rx => result.unwrap_or(Err(McpPeerError::TransportClosed)),
            () = async {
                if let Some(authority) = authority {
                    authority.cancelled().await;
                }
            }, if authority.is_some() => Ok(InboundAdmission::Dropped),
            () = self.cancellation.cancelled() => Ok(InboundAdmission::Dropped),
        }
    }

    async fn fail_request(
        &self,
        request: McpRequestId,
        error: McpPeerError,
    ) -> Result<(), McpPeerError> {
        self.inbound
            .send(McpTransportIncoming::request_failure(request, error))
            .await
            .map_err(|_| McpPeerError::TransportClosed)
    }

    async fn admit_incoming(
        &self,
        message: McpIncoming,
        associated: Option<McpRequestId>,
        authority: Option<&CancellationToken>,
        origin: Option<McpResponseOrigin>,
        method: Option<&str>,
    ) -> Result<InboundAdmission, McpPeerError> {
        let discovery_error = match (&method, &message) {
            (Some("server/discover"), McpIncoming::Error { error, .. }) => Some(error.clone()),
            _ => None,
        };
        let associated_request = associated.clone();
        let observed = message.clone();
        let admission = self
            .send_incoming(message, associated, authority, origin)
            .await?;
        if admission == InboundAdmission::Dropped
            && let Some(request) = associated_request
            && let Some(error) = discovery_error
        {
            self.fail_request(request, McpPeerError::UncorrelatedRemote(Box::new(error)))
                .await?;
            return Ok(InboundAdmission::CorrelatedCompletion);
        }
        if admission == InboundAdmission::CorrelatedCompletion {
            self.observe_protocol(method, &observed);
        }
        Ok(admission)
    }

    async fn acquire_auth(
        &self,
        authority: Option<&CancellationToken>,
    ) -> Result<Option<AuthAcquisition>, McpPeerError> {
        let acquire = self.auth.acquire();
        if let Some(authority) = authority {
            tokio::select! {
                biased;
                () = authority.cancelled() => Ok(None),
                () = self.cancellation.cancelled() => Ok(None),
                result = acquire => result.map(Some),
            }
        } else {
            tokio::select! {
                biased;
                () = self.cancellation.cancelled() => Ok(None),
                result = acquire => result.map(Some),
            }
        }
    }

    async fn control_guard(
        &self,
        authority: Option<&CancellationToken>,
    ) -> Option<tokio::sync::MutexGuard<'_, ()>> {
        let control = self.control.lock();
        if let Some(authority) = authority {
            tokio::select! {
                biased;
                () = authority.cancelled() => None,
                () = self.cancellation.cancelled() => None,
                control = control => Some(control),
            }
        } else {
            tokio::select! {
                biased;
                () = self.cancellation.cancelled() => None,
                control = control => Some(control),
            }
        }
    }

    async fn react_auth(
        &self,
        acquisition: &AuthAcquisition,
        authority: Option<&CancellationToken>,
    ) -> Result<Option<bool>, McpPeerError> {
        let react = self.auth.react(acquisition);
        if let Some(authority) = authority {
            tokio::select! {
                biased;
                () = authority.cancelled() => Ok(None),
                () = self.cancellation.cancelled() => Ok(None),
                result = react => result.map(Some),
            }
        } else {
            tokio::select! {
                biased;
                () = self.cancellation.cancelled() => Ok(None),
                result = react => result.map(Some),
            }
        }
    }

    fn observe_protocol(&self, method: Option<&str>, incoming: &McpIncoming) {
        let McpIncoming::Response { result, .. } = incoming else {
            return;
        };
        let version = match method {
            Some("server/discover") => crate::discovery::DiscoveryResult::decode(result.clone())
                .ok()
                .map(|result| result.selected_version().to_owned()),
            Some("initialize") => {
                crate::discovery::DiscoveryResult::from_initialize(result.clone())
                    .ok()
                    .map(|result| result.selected_version().to_owned())
            }
            _ => None,
        };
        if let Some(version) = version {
            let replacement = self.state.lock().ok().and_then(|mut state| {
                if state.protocol.as_deref() == Some(&version) {
                    return None;
                }
                state.protocol = Some(version);
                state.tool_headers = ToolHeaderCache::default();
                state.common_started.then(|| common_state(&state))
            });
            if let Some(replacement) = replacement {
                self.common.send_replace(Some(replacement));
            }
            if method == Some("server/discover") {
                self.start_common();
            }
        }
        if method == Some("tools/list")
            && let Ok(mut state) = self.state.lock()
        {
            let _ = state.tool_headers.observe_tools_result(result);
        }
    }

    fn start_common(&self) {
        let opening = self.state.lock().ok().map(|mut state| {
            state.common_started = true;
            common_state(&state)
        });
        if let Some(opening) = opening {
            self.common.send_replace(Some(opening));
        }
    }

    fn prepare_dispatch(&self, auth: AuthAcquisition) -> PreparedDispatch {
        let token = auth.token().cloned();
        if let Ok(mut state) = self.state.lock() {
            state.next_sequence = state.next_sequence.wrapping_add(1);
            return PreparedDispatch {
                sequence: state.next_sequence,
                session: state.session.clone(),
                protocol: state.protocol.clone(),
                token,
                auth,
                tool_headers: state.tool_headers.clone(),
            };
        }
        PreparedDispatch {
            sequence: 0,
            session: None,
            protocol: None,
            token,
            auth,
            tool_headers: ToolHeaderCache::default(),
        }
    }

    fn record_cleanup_token(&self, token: Option<&String>) {
        if let Ok(mut state) = self.state.lock() {
            state.cleanup_token = token.cloned();
        }
    }

    async fn cleanup(&self) {
        let Some((session, token, protocol)) = self.state.lock().ok().and_then(|state| {
            state
                .session
                .clone()
                .map(|session| (session, state.cleanup_token.clone(), state.protocol.clone()))
        }) else {
            return;
        };
        self.client
            .delete(ByteDeleteRequest {
                uri: self.uri.clone(),
                session,
                token,
                headers: protocol_headers(
                    self.headers.clone(),
                    protocol.as_deref(),
                    None,
                    &ToolHeaderCache::default(),
                ),
            })
            .await;
    }
}

#[cfg(test)]
pub(super) async fn cancelled_admission_without_ack_for_test()
-> Result<InboundAdmission, McpPeerError> {
    let (common, _common_changes) = watch::channel(None);
    let (tail_tx, _tail_rx) = mpsc::unbounded_channel();
    let (inbound, mut inbound_rx) = mpsc::channel(1);
    let cancellation = CancellationToken::new();
    let shared = Arc::new(HttpShared {
        uri: Arc::from("http://127.0.0.1:1/mcp"),
        headers: HashMap::new(),
        max_event_bytes: 1,
        control_request_timeout: DEFAULT_CONTROL_REQUEST_TIMEOUT,
        auth: Arc::new(AnonymousAuth),
        client: RawHttpClient::new(),
        state: Arc::new(Mutex::new(HttpState::default())),
        control: AsyncMutex::new(()),
        common,
        tail_tx,
        inbound,
        cancellation,
        diagnostics: None,
    });
    let message = McpProtocolCodec::standard()
        .decode(br#"{"jsonrpc":"2.0","method":"notifications/test"}"#.to_vec())
        .map_err(|error| McpPeerError::Protocol(error.to_string()))?;
    let authority = CancellationToken::new();
    let task_authority = authority.clone();
    let task = tokio::spawn(async move {
        shared
            .send_incoming(message, None, Some(&task_authority), None)
            .await
    });
    let pending = tokio::time::timeout(Duration::from_secs(1), inbound_rx.recv())
        .await
        .expect("incoming admission enqueue")
        .expect("incoming admission message");
    authority.cancel();
    let result = tokio::time::timeout(Duration::from_millis(100), task)
        .await
        .expect("caller cancellation must release admission acknowledgement wait")
        .map_err(|error| McpPeerError::Transport(format!("admission test task failed: {error}")))?;
    drop(pending);
    result
}

enum StreamOpening {
    Unsupported,
    Body {
        body: crate::http_client::RawHttpStream,
        origin: McpResponseOrigin,
    },
}

enum StreamOpenError {
    Raw(RawHttpError),
    Peer(McpPeerError),
    Cancelled,
}

struct StreamFailure {
    message: String,
    retryable: bool,
}

impl StreamFailure {
    fn opening(error: StreamOpenError) -> Self {
        match error {
            StreamOpenError::Raw(error) => Self {
                retryable: raw_stream_error_retryable(&error),
                message: map_raw_error_without_auth(error).to_string(),
            },
            StreamOpenError::Peer(error) => Self {
                message: error.to_string(),
                retryable: false,
            },
            StreamOpenError::Cancelled => Self {
                message: "MCP response stream cancelled".to_owned(),
                retryable: false,
            },
        }
    }

    fn body(error: crate::http_client::SseError) -> Self {
        Self {
            retryable: error.is_retryable(),
            message: format!("MCP SSE failed: {error}"),
        }
    }

    fn permanent(message: String) -> Self {
        Self {
            message,
            retryable: false,
        }
    }
}

fn raw_stream_error_retryable(error: &RawHttpError) -> bool {
    match error {
        RawHttpError::Backend(HttpBackendError::Request(_)) => true,
        RawHttpError::Backend(HttpBackendError::Status { status, .. }) => {
            *status == http::StatusCode::REQUEST_TIMEOUT
                || *status == http::StatusCode::TOO_MANY_REQUESTS
                || status.is_server_error()
        }
        _ => false,
    }
}

fn response_origin(opening: &McpResponseOrigin, metadata: &HttpMetadata) -> McpResponseOrigin {
    McpResponseOrigin::new(
        metadata
            .session
            .as_deref()
            .map(Arc::<str>::from)
            .or_else(|| opening.session().cloned()),
        metadata
            .protocol
            .as_deref()
            .filter(|protocol| *protocol == crate::discovery::MCP_PROTOCOL_VERSION)
            .map(str::to_owned)
            .or_else(|| opening.protocol().map(str::to_owned)),
    )
}

fn empty_result() -> Result<Arc<RawValue>, McpPeerError> {
    pi_core::json::parse_raw_value(b"{}").map_err(|error| McpPeerError::Protocol(error.to_string()))
}

fn message_answers(message: &McpIncoming, request: &McpRequestId) -> bool {
    match message {
        McpIncoming::Response { id, .. } | McpIncoming::Error { id: Some(id), .. } => {
            request.matches_response(id)
        }
        McpIncoming::Batch { messages, .. } => messages
            .iter()
            .any(|message| message_answers(message, request)),
        McpIncoming::Request { .. }
        | McpIncoming::Notification { .. }
        | McpIncoming::Error { id: None, .. } => false,
    }
}

fn capture_metadata(
    state: &Arc<Mutex<HttpState>>,
    common: &watch::Sender<Option<CommonStreamState>>,
    sequence: u64,
    metadata: &HttpMetadata,
) {
    if metadata.session.is_none() && metadata.protocol.is_none() {
        return;
    }
    let replacement = state.lock().ok().and_then(|mut state| {
        if state.retired || sequence < state.metadata_sequence {
            return None;
        }
        state.metadata_sequence = sequence;
        let protocol = metadata
            .protocol
            .as_deref()
            .filter(|protocol| *protocol == crate::discovery::MCP_PROTOCOL_VERSION)
            .map(str::to_owned);
        let session = metadata.session.as_deref();
        if session.is_none_or(|session| state.session.as_deref() == Some(session))
            && protocol
                .as_ref()
                .is_none_or(|protocol| state.protocol.as_ref() == Some(protocol))
        {
            return None;
        }
        if let Some(session) = session {
            state.session = Some(Arc::from(session));
        }
        if let Some(protocol) = protocol {
            state.protocol = Some(protocol);
        }
        state.tool_headers = ToolHeaderCache::default();
        state.common_started.then(|| common_state(&state))
    });
    if let Some(replacement) = replacement {
        common.send_replace(Some(replacement));
    }
}

fn common_state(state: &HttpState) -> CommonStreamState {
    CommonStreamState {
        session: state.session.clone(),
        protocol: state.protocol.clone(),
    }
}

fn auth_recoverable(error: &HttpBackendError) -> bool {
    matches!(
        error,
        HttpBackendError::Authentication {
            insufficient_scope: false,
            ..
        }
    )
}

fn map_raw_error(error: RawHttpError, auth: &dyn HttpAuth) -> McpPeerError {
    match error {
        RawHttpError::Backend(error) => map_backend_error_for_auth(error, auth),
        RawHttpError::Protocol(error) => McpPeerError::Protocol(error.to_string()),
    }
}

fn map_raw_error_without_auth(error: RawHttpError) -> McpPeerError {
    match error {
        RawHttpError::Backend(error) => map_backend_error(error, false),
        RawHttpError::Protocol(error) => McpPeerError::Protocol(error.to_string()),
    }
}

fn map_backend_error_for_auth(error: HttpBackendError, auth: &dyn HttpAuth) -> McpPeerError {
    let insufficient_scope = matches!(
        &error,
        HttpBackendError::Authentication {
            insufficient_scope: true,
            ..
        }
    );
    map_backend_error(error, auth.rejection_requires_sign_in(insufficient_scope))
}

fn map_backend_error(error: HttpBackendError, requires_sign_in: bool) -> McpPeerError {
    match error {
        HttpBackendError::Authentication { challenge, .. } => {
            McpPeerError::Http(Arc::new(McpHttpFailure::Authentication {
                challenge,
                requires_sign_in,
            }))
        }
        HttpBackendError::SessionExpired => {
            McpPeerError::Http(Arc::new(McpHttpFailure::SessionExpired))
        }
        HttpBackendError::Status { status, .. } => {
            McpPeerError::Http(Arc::new(McpHttpFailure::Status {
                status: status.as_u16(),
                transient: matches!(status.as_u16(), 408 | 429)
                    || status.is_server_error() && status != http::StatusCode::NOT_IMPLEMENTED,
            }))
        }
        HttpBackendError::Request(error) => {
            let status = error.status();
            let transient = status.is_some_and(|status| {
                matches!(status.as_u16(), 408 | 429)
                    || status.is_server_error() && status != http::StatusCode::NOT_IMPLEMENTED
            }) || error.is_connect()
                || error.is_timeout()
                || error.is_request()
                || error.is_body();
            McpPeerError::Http(Arc::new(match status {
                Some(status) => McpHttpFailure::Status {
                    status: status.as_u16(),
                    transient,
                },
                None => McpHttpFailure::Network { transient },
            }))
        }
        HttpBackendError::InvalidHeader
        | HttpBackendError::MissingReply
        | HttpBackendError::UnsupportedContentType
        | HttpBackendError::BodyLimit { .. } => {
            McpPeerError::Http(Arc::new(McpHttpFailure::Protocol))
        }
    }
}

fn protocol_headers(
    mut headers: HashMap<HeaderName, HeaderValue>,
    protocol: Option<&str>,
    outbound: Option<&McpOutbound>,
    tools: &ToolHeaderCache,
) -> HashMap<HeaderName, HeaderValue> {
    let protocol = protocol
        .map(str::to_owned)
        .or_else(|| setup_protocol(outbound));
    if let Some(protocol) = protocol
        .as_deref()
        .and_then(|protocol| HeaderValue::from_str(protocol).ok())
    {
        headers.insert(HeaderName::from_static("mcp-protocol-version"), protocol);
    }
    if protocol.as_deref() != Some(crate::discovery::MCP_PROTOCOL_VERSION) {
        return headers;
    }
    let method = match outbound {
        Some(McpOutbound::Request { method, .. })
        | Some(McpOutbound::Notification { method, .. }) => method,
        _ => return headers,
    };
    if let Ok(value) = HeaderValue::from_str(method) {
        headers.insert(HeaderName::from_static("mcp-method"), value);
    }
    let Some(params) = outbound.and_then(|outbound| match outbound {
        McpOutbound::Request { params, .. } | McpOutbound::Notification { params, .. } => {
            params.as_ref()
        }
        McpOutbound::Response { .. } | McpOutbound::Error { .. } => None,
    }) else {
        return headers;
    };
    let field = match method.as_str() {
        "tools/call" | "prompts/get" => "name",
        "resources/read" | "resources/subscribe" | "resources/unsubscribe" => "uri",
        "tasks/get" | "tasks/update" | "tasks/cancel" => "taskId",
        _ => return headers,
    };
    let Ok(Some(name)) = string_member(params, field) else {
        return headers;
    };
    headers.insert(HeaderName::from_static("mcp-name"), encoded_header(&name));
    if method != "tools/call" {
        return headers;
    }
    let Some(rules) = tools.0.get(&name) else {
        return headers;
    };
    let Ok(Some(arguments)) = document_member(params, "arguments") else {
        return headers;
    };
    for rule in rules {
        let Ok(Some(value)) = document_member(&arguments, &rule.property) else {
            continue;
        };
        let text = match crate::wire::raw_kind(&value) {
            JsonKind::String => serde_json::from_str(value.get()).ok(),
            JsonKind::Number => Some(value.get().to_owned()),
            JsonKind::Bool => Some(value.get().to_owned()),
            JsonKind::Null | JsonKind::Array | JsonKind::Object => None,
        };
        if let Some(text) = text {
            headers.insert(rule.header.clone(), encoded_header(&text));
        }
    }
    headers
}

fn setup_protocol(outbound: Option<&McpOutbound>) -> Option<String> {
    let (method, params) = match outbound? {
        McpOutbound::Request { method, params, .. }
        | McpOutbound::Notification { method, params } => (method.as_str(), params.as_ref()),
        McpOutbound::Response { .. } | McpOutbound::Error { .. } => return None,
    };
    match method {
        "server/discover" => Some(crate::discovery::MCP_PROTOCOL_VERSION.to_owned()),
        "initialize" => params.and_then(crate::discovery::initialize_protocol_version),
        _ => None,
    }
}

fn encoded_header(value: &str) -> HeaderValue {
    let must_encode = value.starts_with([' ', '\t'])
        || value.ends_with([' ', '\t'])
        || !value.bytes().all(|byte| (0x20..=0x7e).contains(&byte))
        || value.starts_with("=?base64?") && value.ends_with("?=");
    let value = if must_encode {
        format!(
            "=?base64?{}?=",
            base64::engine::general_purpose::STANDARD.encode(value)
        )
    } else {
        value.to_owned()
    };
    let mut value = HeaderValue::from_str(&value).expect("visible ASCII or base64 header");
    value.set_sensitive(true);
    value
}

fn document_member(
    document: &Arc<RawValue>,
    expected: &str,
) -> Result<Option<Arc<RawValue>>, McpPeerError> {
    if crate::wire::raw_kind(document) != JsonKind::Object {
        return Ok(None);
    }
    for (name, value) in crate::wire::raw_members(document)
        .map_err(|error| McpPeerError::Protocol(error.to_string()))?
    {
        if name == expected {
            return Ok(Some(value));
        }
    }
    Ok(None)
}

fn string_member(document: &Arc<RawValue>, expected: &str) -> Result<Option<String>, McpPeerError> {
    let found = document_member(document, expected)?;
    found
        .as_ref()
        .map(|value| {
            serde_json::from_str(value.get())
                .map_err(|error| McpPeerError::Protocol(error.to_string()))
        })
        .transpose()
}

impl ToolHeaderCache {
    fn observe_tools_result(&mut self, result: &Arc<RawValue>) -> Result<(), McpPeerError> {
        let Some(tools) = document_member(result, "tools")? else {
            return Ok(());
        };
        if crate::wire::raw_kind(&tools) != JsonKind::Array {
            return Ok(());
        }
        let entries = crate::wire::raw_array(&tools)
            .map_err(|error| McpPeerError::Protocol(error.to_string()))?;
        let mut updates = Vec::new();
        for tool in entries {
            let Ok(Some(name)) = string_member(&tool, "name") else {
                continue;
            };
            let rules = document_member(&tool, "inputSchema")?
                .map(|schema| parameter_rules(&schema))
                .transpose()?
                .flatten();
            updates.push((name, rules));
        }
        for (name, rules) in updates {
            self.0.remove(&name);
            if let Some(rules) = rules {
                self.0.insert(name, rules);
            }
        }
        Ok(())
    }
}

fn parameter_rules(schema: &Arc<RawValue>) -> Result<Option<Vec<ParamHeaderRule>>, McpPeerError> {
    let Some(properties) = document_member(schema, "properties")? else {
        return Ok(Some(Vec::new()));
    };
    if crate::wire::raw_kind(&properties) != JsonKind::Object {
        return Ok(Some(Vec::new()));
    }
    let property_documents = crate::wire::raw_members(&properties)
        .map_err(|error| McpPeerError::Protocol(error.to_string()))?;
    let mut rules = Vec::new();
    let mut seen = HashSet::new();
    for (property, property_schema) in property_documents {
        if nested_annotation(&property_schema)? {
            return Ok(None);
        }
        let Some(annotation) = document_member(&property_schema, "x-mcp-header")? else {
            continue;
        };
        let Ok(annotation) = serde_json::from_str::<String>(annotation.get()) else {
            return Ok(None);
        };
        let Ok(normalized) = HeaderName::from_bytes(annotation.as_bytes()) else {
            return Ok(None);
        };
        if !seen.insert(normalized) {
            return Ok(None);
        }
        let Some(kind) = string_member(&property_schema, "type")? else {
            return Ok(None);
        };
        if !matches!(kind.as_str(), "string" | "integer" | "boolean") {
            return Ok(None);
        }
        let Ok(header) = HeaderName::from_bytes(format!("mcp-param-{annotation}").as_bytes())
        else {
            return Ok(None);
        };
        rules.push(ParamHeaderRule { property, header });
    }
    Ok(Some(rules))
}

fn nested_annotation(document: &Arc<RawValue>) -> Result<bool, McpPeerError> {
    if crate::wire::raw_kind(document) != JsonKind::Object {
        return Ok(false);
    }
    let mut children = Vec::new();
    for (name, value) in crate::wire::raw_members(document)
        .map_err(|error| McpPeerError::Protocol(error.to_string()))?
    {
        if name != "x-mcp-header" {
            children.push(value);
        }
    }
    for child in children {
        if contains_annotation(&child)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn contains_annotation(document: &Arc<RawValue>) -> Result<bool, McpPeerError> {
    let mut pending = vec![document.clone()];
    while let Some(document) = pending.pop() {
        match crate::wire::raw_kind(&document) {
            JsonKind::Object => {
                for (name, value) in crate::wire::raw_members(&document)
                    .map_err(|error| McpPeerError::Protocol(error.to_string()))?
                {
                    if name == "x-mcp-header" {
                        return Ok(true);
                    }
                    pending.push(value);
                }
            }
            JsonKind::Array => {
                pending.extend(
                    crate::wire::raw_array(&document)
                        .map_err(|error| McpPeerError::Protocol(error.to_string()))?,
                );
            }
            JsonKind::Null | JsonKind::Bool | JsonKind::Number | JsonKind::String => {}
        }
    }
    Ok(false)
}

#[cfg(test)]
mod direct_tests {
    use super::*;

    struct BlockingAuth {
        entered: tokio::sync::Semaphore,
        release: tokio::sync::Semaphore,
    }

    #[async_trait::async_trait]
    impl HttpAuth for BlockingAuth {
        async fn token(&self) -> Result<Option<String>, McpPeerError> {
            self.entered.add_permits(1);
            self.release.acquire().await.unwrap().forget();
            Ok(Some("token".to_owned()))
        }
    }

    fn document(raw: String) -> Arc<RawValue> {
        pi_core::json::parse_raw_value(raw.as_bytes()).unwrap()
    }

    #[test]
    fn fresh_transport_headers_use_only_the_protocol_owned_by_setup_request() {
        assert!(HttpState::default().protocol.is_none());
        let tools = ToolHeaderCache::default();
        let discover = McpOutbound::Notification {
            method: "server/discover".into(),
            params: None,
        };
        assert_eq!(
            setup_protocol(Some(&discover)).as_deref(),
            Some(crate::discovery::MCP_PROTOCOL_VERSION)
        );
        let discover_headers = protocol_headers(HashMap::new(), None, Some(&discover), &tools);
        assert_eq!(
            discover_headers
                .get(&HeaderName::from_static("mcp-protocol-version"))
                .and_then(|value| value.to_str().ok()),
            Some(crate::discovery::MCP_PROTOCOL_VERSION)
        );
        assert_eq!(
            discover_headers[&HeaderName::from_static("mcp-method")],
            "server/discover"
        );

        let initialize = McpOutbound::Notification {
            method: "initialize".into(),
            params: Some(document(r#"{"protocolVersion":"2025-11-25"}"#.to_owned())),
        };
        let initialize_headers = protocol_headers(HashMap::new(), None, Some(&initialize), &tools);
        assert_eq!(
            initialize_headers[&HeaderName::from_static("mcp-protocol-version")],
            "2025-11-25"
        );
        assert!(!initialize_headers.contains_key(&HeaderName::from_static("mcp-method")));

        let ping = McpOutbound::Notification {
            method: "ping".into(),
            params: None,
        };
        assert!(
            !protocol_headers(HashMap::new(), None, Some(&ping), &tools)
                .contains_key(&HeaderName::from_static("mcp-protocol-version"))
        );
    }

    #[test]
    fn deeply_nested_tool_schema_header_scan_is_stack_safe() {
        std::thread::Builder::new()
            .stack_size(64 * 1024)
            .spawn(|| {
                let depth = 20_000;
                let mut raw = String::from(r#"{"properties":{"value":{"type":"object","schema":"#);
                raw.push_str(&"[".repeat(depth));
                raw.push_str(r#"{"x-mcp-header":"nested"}"#);
                raw.push_str(&"]".repeat(depth));
                raw.push_str("}}}");
                assert!(parameter_rules(&document(raw)).unwrap().is_none());
            })
            .unwrap()
            .join()
            .unwrap();
    }

    #[test]
    fn paginated_tool_header_rules_accumulate_across_pages() {
        let mut cache = ToolHeaderCache::default();
        cache
            .observe_tools_result(&document(
                r#"{"tools":[{"name":"first","inputSchema":{"properties":{"tenant":{"type":"string","x-mcp-header":"tenant"}}}}]}"#.to_owned(),
            ))
            .unwrap();
        cache
            .observe_tools_result(&document(
                r#"{"tools":[{"name":"second","inputSchema":{"properties":{"region":{"type":"string","x-mcp-header":"region"}}}}]}"#.to_owned(),
            ))
            .unwrap();

        assert!(cache.0.contains_key("first"));
        assert!(cache.0.contains_key("second"));

        cache
            .observe_tools_result(&document(
                r#"{"tools":[{"name":"first","inputSchema":{"properties":{"tenant":{"type":"object","nested":{"x-mcp-header":"stale"}}}}}]}"#.to_owned(),
            ))
            .unwrap();

        assert!(!cache.0.contains_key("first"));
        assert!(cache.0.contains_key("second"));
    }

    #[tokio::test]
    async fn dropped_response_does_not_commit_protocol_state() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let (common, _common_rx) = watch::channel(None);
        let (tail_tx, _tail_rx) = mpsc::unbounded_channel();
        let (inbound, mut inbound_rx) = mpsc::channel(1);
        let shared = Arc::new(HttpShared {
            uri: "http://127.0.0.1:9/mcp".into(),
            headers: HashMap::new(),
            max_event_bytes: 1024,
            control_request_timeout: DEFAULT_CONTROL_REQUEST_TIMEOUT,
            auth: Arc::new(AnonymousAuth),
            client: RawHttpClient::new(),
            state: Arc::new(Mutex::new(HttpState::default())),
            control: AsyncMutex::new(()),
            common,
            tail_tx,
            inbound,
            cancellation: CancellationToken::new(),
            diagnostics: None,
        });
        tokio::spawn(async move {
            let incoming = inbound_rx.recv().await.unwrap();
            let McpTransportIncoming::Message { admission, .. } = incoming else {
                panic!("expected protocol message")
            };
            admission
                .unwrap()
                .send(Ok(InboundAdmission::Dropped))
                .unwrap();
        });
        let message = McpProtocolCodec::standard()
            .decode(br#"{"jsonrpc":"2.0","id":99,"result":{"protocolVersion":"wrong"}}"#.to_vec())
            .unwrap();
        let associated = match McpProtocolCodec::standard()
            .decode(br#"{"jsonrpc":"2.0","id":1,"method":"initialize"}"#.to_vec())
            .unwrap()
        {
            McpIncoming::Request { id, .. } => id,
            _ => unreachable!(),
        };

        shared
            .admit_incoming(message, Some(associated), None, None, Some("initialize"))
            .await
            .unwrap();

        assert!(shared.state.lock().unwrap().protocol.is_none());
    }

    #[tokio::test]
    async fn cancelled_setup_ping_stops_waiting_for_auth() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let auth = Arc::new(BlockingAuth {
            entered: tokio::sync::Semaphore::new(0),
            release: tokio::sync::Semaphore::new(0),
        });
        let (common, _common_rx) = watch::channel(None);
        let (tail_tx, _tail_rx) = mpsc::unbounded_channel();
        let (inbound, _inbound_rx) = mpsc::channel(1);
        let shared = Arc::new(HttpShared {
            uri: "http://127.0.0.1:9/mcp".into(),
            headers: HashMap::new(),
            max_event_bytes: 1024,
            control_request_timeout: DEFAULT_CONTROL_REQUEST_TIMEOUT,
            auth: auth.clone(),
            client: RawHttpClient::new(),
            state: Arc::new(Mutex::new(HttpState::default())),
            control: AsyncMutex::new(()),
            common,
            tail_tx,
            inbound,
            cancellation: CancellationToken::new(),
            diagnostics: None,
        });
        let id = match McpProtocolCodec::standard()
            .decode(br#"{"jsonrpc":"2.0","id":7,"method":"ping"}"#.to_vec())
            .unwrap()
        {
            McpIncoming::Request { id, .. } => id,
            _ => unreachable!(),
        };
        let authority = CancellationToken::new();
        let task = tokio::spawn({
            let shared = shared.clone();
            let authority = authority.clone();
            async move {
                shared
                    .post_setup_response(
                        id,
                        McpResponseOrigin::new(None, Some("2026-07-28".to_owned())),
                        Some(&authority),
                    )
                    .await
            }
        });
        auth.entered.acquire().await.unwrap().forget();
        authority.cancel();

        tokio::time::timeout(Duration::from_millis(100), task)
            .await
            .expect("cancelled setup Ping must release its response-tail task")
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn setup_ping_post_has_a_control_timeout() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let uri: Arc<str> = format!("http://{}/mcp", listener.local_addr().unwrap()).into();
        let router = axum::Router::new().route(
            "/mcp",
            axum::routing::post(|| async {
                std::future::pending::<axum::http::StatusCode>().await
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let (common, _common_rx) = watch::channel(None);
        let (tail_tx, _tail_rx) = mpsc::unbounded_channel();
        let (inbound, _inbound_rx) = mpsc::channel(1);
        let shared = HttpShared {
            uri,
            headers: HashMap::new(),
            max_event_bytes: 1024,
            control_request_timeout: Duration::from_millis(20),
            auth: Arc::new(AnonymousAuth),
            client: RawHttpClient::new(),
            state: Arc::new(Mutex::new(HttpState::default())),
            control: AsyncMutex::new(()),
            common,
            tail_tx,
            inbound,
            cancellation: CancellationToken::new(),
            diagnostics: None,
        };
        let id = match McpProtocolCodec::standard()
            .decode(br#"{"jsonrpc":"2.0","id":8,"method":"ping"}"#.to_vec())
            .unwrap()
        {
            McpIncoming::Request { id, .. } => id,
            _ => unreachable!(),
        };

        let error = shared
            .post_setup_response(id, McpResponseOrigin::new(None, None), None)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("control request timed out"));
        server.abort();
    }

    #[tokio::test]
    async fn setup_ping_responses_share_the_serial_control_lane() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let uri: Arc<str> = format!("http://{}/mcp", listener.local_addr().unwrap()).into();
        let router = axum::Router::new().route(
            "/mcp",
            axum::routing::post(|| async { axum::http::StatusCode::ACCEPTED }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let auth = Arc::new(BlockingAuth {
            entered: tokio::sync::Semaphore::new(0),
            release: tokio::sync::Semaphore::new(0),
        });
        let (common, _common_rx) = watch::channel(None);
        let (tail_tx, _tail_rx) = mpsc::unbounded_channel();
        let (inbound, _inbound_rx) = mpsc::channel(1);
        let shared = Arc::new(HttpShared {
            uri,
            headers: HashMap::new(),
            max_event_bytes: 1024,
            control_request_timeout: DEFAULT_CONTROL_REQUEST_TIMEOUT,
            auth: auth.clone(),
            client: RawHttpClient::new(),
            state: Arc::new(Mutex::new(HttpState::default())),
            control: AsyncMutex::new(()),
            common,
            tail_tx,
            inbound,
            cancellation: CancellationToken::new(),
            diagnostics: None,
        });
        let id = |value| match McpProtocolCodec::standard()
            .decode(format!(r#"{{"jsonrpc":"2.0","id":{value},"method":"ping"}}"#).into_bytes())
            .unwrap()
        {
            McpIncoming::Request { id, .. } => id,
            _ => unreachable!(),
        };
        let first = tokio::spawn({
            let shared = shared.clone();
            async move {
                shared
                    .post_setup_response(id(1), McpResponseOrigin::new(None, None), None)
                    .await
            }
        });
        let second = tokio::spawn({
            let shared = shared.clone();
            async move {
                shared
                    .post_setup_response(id(2), McpResponseOrigin::new(None, None), None)
                    .await
            }
        });

        auth.entered.acquire().await.unwrap().forget();
        assert!(
            tokio::time::timeout(Duration::from_millis(20), auth.entered.acquire())
                .await
                .is_err(),
            "a second setup Ping entered the serial control lane"
        );
        auth.release.add_permits(1);
        auth.entered.acquire().await.unwrap().forget();
        auth.release.add_permits(1);

        first.await.unwrap().unwrap();
        second.await.unwrap().unwrap();
        server.abort();
    }
}
