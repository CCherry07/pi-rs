//! Pi's HTTP boundary with private response envelopes and a stock SDK adapter.
//!
//! HTTP status precedes RPC decoding. This backend never refreshes, replays, negotiates,
//! or schedules. Ordered JSON member dispatch belongs to the sole private worker.
//! Remaining session-rotation races stay tracked separately from the implemented response capture.
mod backend;
#[cfg(test)]
mod error;
#[cfg(test)]
mod post;
mod raw;
mod sse;
#[cfg(test)]
mod stream;

pub(crate) use backend::{
    ByteDeleteRequest, BytePostRequest, ByteStreamRequest, HttpBackendError, HttpMetadata,
    HttpStream as RawHttpStream,
};
#[cfg(test)]
pub(crate) use error::{AuthRejection, NetworkErrorFlags, PiHttpClientError};
#[cfg(test)]
pub(crate) use post::{JsonMessageIter, JsonMessages, PostRequest, PostResponse};
pub(crate) use raw::{RawHttpClient, RawHttpError, RawPostResponse};
pub(crate) use sse::SseError;
#[cfg(test)]
pub(crate) use sse::bounded_chunks as bounded_sse_chunks;
#[cfg(test)]
pub(crate) use stream::{HttpClient, HttpStream, StreamRequest, StreamResponse};

#[cfg(test)]
use std::collections::HashMap;
#[cfg(test)]
use std::sync::Arc;

#[cfg(test)]
use futures::{StreamExt, stream::BoxStream};
#[cfg(test)]
use http::{HeaderMap, Method, header};
#[cfg(test)]
use http::{HeaderName, HeaderValue, StatusCode};
#[cfg(test)]
use rmcp::model::{ClientJsonRpcMessage, ClientRequest, ProtocolVersion};
#[cfg(test)]
use rmcp::transport::streamable_http_client::{
    StreamableHttpClient, StreamableHttpClientTransportConfig, StreamableHttpError,
    StreamableHttpPostResponse,
};

#[cfg(test)]
use crate::client::operation::RequestControl;

#[cfg(test)]
use backend::{MAX_JSON_BYTES, observed_insufficient_scope, scope_challenge};

#[cfg(test)]
pub(crate) type HttpError = StreamableHttpError<PiHttpClientError>;

/// The sole HTTP worker shares the original typed failure among recovery waiters.
/// Accept direct backend errors too; never reconstruct status from formatted text.
#[cfg(test)]
pub(crate) fn transport_error<'a>(
    error: &'a (dyn std::error::Error + 'static),
) -> Option<&'a HttpError> {
    error
        .downcast_ref::<HttpError>()
        .or_else(|| error.downcast_ref::<Arc<HttpError>>().map(AsRef::as_ref))
}
#[cfg(test)]
const SESSION_HEADER: &str = "mcp-session-id";

#[cfg(test)]
pub(crate) type DispatchProvider = Arc<dyn Fn() -> HttpDispatch + Send + Sync>;
#[cfg(test)]
pub(crate) type SessionObserver = Arc<dyn Fn(&str, Option<&ProtocolVersion>) + Send + Sync>;

#[cfg(test)]
pub(crate) struct HttpDispatch {
    pub(crate) session: Option<Arc<str>>,
    pub(crate) version: Option<ProtocolVersion>,
    pub(crate) headers: HashMap<HeaderName, HeaderValue>,
}

#[cfg(test)]
#[derive(Clone, Copy)]
enum RequestOrigin {
    DiscoverUnattached,
    Other,
}

#[cfg(test)]
#[derive(Clone, Default)]
pub(crate) struct PiHttpClient(backend::HttpBackend);

#[cfg(test)]
impl PiHttpClient {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn backend(&self) -> &backend::HttpBackend {
        &self.0
    }

    #[cfg(test)]
    fn request(
        &self,
        method: Method,
        uri: &str,
        session: Option<&str>,
        last_event: Option<&str>,
        token: Option<&str>,
        custom: HashMap<HeaderName, HeaderValue>,
    ) -> Result<(reqwest::RequestBuilder, bool), HttpError> {
        let wire_session =
            session.is_some_and(|session| !session.is_empty()) || has_session_header(&custom);
        self.0
            .build_request(method, uri, session, last_event, token, custom)
            .map(|request| (request, wire_session))
            .map_err(backend_error)
    }
}

#[cfg(test)]
fn has_session_header(headers: &HashMap<HeaderName, HeaderValue>) -> bool {
    headers
        .keys()
        .any(|name| name.as_str().eq_ignore_ascii_case(SESSION_HEADER))
}

#[cfg(test)]
fn client_error(error: PiHttpClientError) -> HttpError {
    StreamableHttpError::Client(error)
}

#[cfg(test)]
fn network_error(error: reqwest::Error) -> HttpError {
    client_error(error.into())
}

#[cfg(test)]
fn backend_error(error: backend::HttpBackendError) -> HttpError {
    match error {
        backend::HttpBackendError::Request(error) => network_error(error),
        backend::HttpBackendError::InvalidHeader => {
            client_error(PiHttpClientError::protocol("Invalid MCP HTTP header"))
        }
        backend::HttpBackendError::Authentication {
            status,
            challenge,
            insufficient_scope,
        } => client_error(PiHttpClientError::auth(
            status,
            challenge,
            insufficient_scope,
        )),
        backend::HttpBackendError::SessionExpired => StreamableHttpError::SessionExpired,
        backend::HttpBackendError::Status {
            status,
            discover_rejection,
        } => client_error(PiHttpClientError::response(
            status,
            if discover_rejection {
                RequestOrigin::DiscoverUnattached
            } else {
                RequestOrigin::Other
            },
        )),
        backend::HttpBackendError::MissingReply => client_error(PiHttpClientError::missing_reply()),
        backend::HttpBackendError::UnsupportedContentType => client_error(
            PiHttpClientError::protocol("Unsupported MCP response content type"),
        ),
        backend::HttpBackendError::BodyLimit { kind, limit } => {
            client_error(PiHttpClientError::limit(kind, limit))
        }
    }
}

#[cfg(test)]
fn compat_sse_error(error: SseError) -> sse_stream::Error {
    let error = match error {
        SseError::Network(error) => PiHttpClientError::request(error),
        SseError::PendingLineLimit { limit } | SseError::EventLimit { limit } => {
            PiHttpClientError::limit("SSE event", limit)
        }
    };
    sse_stream::Error::Body(Box::new(error))
}

#[cfg(test)]
pub(crate) fn compat_sse_stream(body: backend::HttpStream) -> stream::HttpStream {
    body.map(|item| item.map_err(compat_sse_error)).boxed()
}

#[cfg(test)]
impl StreamableHttpClient for PiHttpClient {
    type Error = PiHttpClientError;

    async fn post_message(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        auth_token: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<StreamableHttpPostResponse, HttpError> {
        self.post_message_with_max_sse_event_size(
            uri,
            message,
            session_id,
            auth_token,
            custom_headers,
            StreamableHttpClientTransportConfig::default().max_sse_event_size,
        )
        .await
    }

    async fn post_message_with_max_sse_event_size(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        auth_token: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
        max_sse_event_size: usize,
    ) -> Result<StreamableHttpPostResponse, HttpError> {
        PostRequest::from_sdk(
            uri,
            message,
            session_id,
            auth_token.clone(),
            custom_headers,
            max_sse_event_size,
        )
        .execute(self, auth_token)
        .await?
        .into_sdk()
    }

    async fn get_stream(
        &self,
        uri: Arc<str>,
        session_id: Option<Arc<str>>,
        last_event_id: Option<String>,
        auth_token: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<BoxStream<'static, Result<sse_stream::Sse, sse_stream::Error>>, HttpError> {
        self.get_stream_with_max_sse_event_size(
            uri,
            session_id,
            last_event_id,
            auth_token,
            custom_headers,
            StreamableHttpClientTransportConfig::default().max_sse_event_size,
        )
        .await
    }

    async fn get_stream_with_max_sse_event_size(
        &self,
        uri: Arc<str>,
        session_id: Option<Arc<str>>,
        last_event_id: Option<String>,
        auth_token: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
        max_sse_event_size: usize,
    ) -> Result<BoxStream<'static, Result<sse_stream::Sse, sse_stream::Error>>, HttpError> {
        // Keep the public SDK stream-only contract; the product worker retains metadata.
        StreamRequest::from_sdk(
            uri,
            session_id,
            last_event_id,
            auth_token.clone(),
            custom_headers,
            max_sse_event_size,
        )
        .execute(self, auth_token)
        .await
        .map(|response| response.body)
    }

    async fn delete_session(
        &self,
        uri: Arc<str>,
        session_id: Arc<str>,
        auth_token: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<(), HttpError> {
        let _ = self
            .0
            .delete_bytes(&backend::ByteDeleteRequest {
                uri,
                session: session_id,
                token: auth_token,
                headers: custom_headers,
            })
            .await;
        Ok(())
    }
}

#[cfg(test)]
mod tests;
