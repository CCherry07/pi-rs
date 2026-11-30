//! Private POST envelope: JSON members remain JSON, never synthesized SSE or RPC replies.
use super::*;
use rmcp::model::ServerJsonRpcMessage;

pub(crate) struct PostRequest {
    pub(crate) uri: Arc<str>,
    pub(crate) message: ClientJsonRpcMessage,
    pub(crate) session: Option<Arc<str>>,
    pub(crate) token: Option<String>,
    pub(crate) headers: HashMap<HeaderName, HeaderValue>,
    pub(crate) max_event_bytes: usize,
    /// Re-evaluated after each credential wait/retry, immediately before dispatch.
    pub(crate) dispatch: Option<DispatchProvider>,
    /// Successful response metadata is observable before content/body validation, matching the
    /// transport's session-capture order without adding it to public SDK error types.
    pub(crate) session_observer: Option<SessionObserver>,
}

pub(crate) enum PostResponse {
    Accepted(Option<String>),
    Json(JsonMessages, Option<String>),
    Sse(HttpStream, Option<String>),
}

pub(crate) struct JsonMessages(serde_json::Value);
impl JsonMessages {
    // Decode members at dispatch, not all-or-nothing: legacy emits the valid prefix
    // before the first malformed member. A syntactically invalid document emits none.
    pub(crate) fn is_batch(&self) -> bool {
        self.0.is_array()
    }

    pub(crate) fn into_iter(self) -> JsonMessageIter {
        let members = match self.0 {
            serde_json::Value::Array(members) => members,
            member => vec![member],
        };
        JsonMessageIter(members.into_iter())
    }

    pub(crate) fn into_single(self) -> Result<ServerJsonRpcMessage, HttpError> {
        decode(self.0)
    }
}

pub(crate) struct JsonMessageIter(std::vec::IntoIter<serde_json::Value>);
impl Iterator for JsonMessageIter {
    type Item = Result<ServerJsonRpcMessage, HttpError>;
    fn next(&mut self) -> Option<Self::Item> {
        self.0.next().map(decode)
    }
}

fn decode(value: serde_json::Value) -> Result<ServerJsonRpcMessage, HttpError> {
    serde_json::from_value(value)
        .map_err(|_| client_error(PiHttpClientError::protocol("Invalid MCP JSON response")))
}

impl PostResponse {
    // Preserve the stock public adapter's single-message contract for its direct callers.
    // The product worker consumes this private envelope instead; no SDK type is modified.
    pub(crate) fn into_sdk(self) -> Result<StreamableHttpPostResponse, HttpError> {
        Ok(match self {
            Self::Accepted(_) => StreamableHttpPostResponse::Accepted,
            Self::Json(messages, session) => {
                StreamableHttpPostResponse::Json(messages.into_single()?, session)
            }
            Self::Sse(body, session) => StreamableHttpPostResponse::Sse(body, session),
        })
    }
}

impl PostRequest {
    pub(crate) fn from_sdk(
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session: Option<Arc<str>>,
        token: Option<String>,
        headers: HashMap<HeaderName, HeaderValue>,
        max_event_bytes: usize,
    ) -> Self {
        Self {
            uri,
            message,
            session,
            token,
            headers,
            max_event_bytes,
            dispatch: None,
            session_observer: None,
        }
    }

    /// Runs after credential acquisition, preserving the existing POST dispatch fence.
    pub(crate) async fn execute(
        &self,
        client: &PiHttpClient,
        auth_token: Option<String>,
    ) -> Result<PostResponse, HttpError> {
        let PostRequest {
            uri,
            message,
            session: session_id,
            headers: custom_headers,
            max_event_bytes: max_sse_event_size,
            dispatch,
            session_observer,
            ..
        } = self;
        let control = RequestControl::from_message(message);
        let wants_reply = matches!(&message, ClientJsonRpcMessage::Request(_));
        let discover = matches!(&message, ClientJsonRpcMessage::Request(request)
            if matches!(&request.request, ClientRequest::DiscoverRequest(_)));
        if let Some(control) = control.as_ref() {
            control
                .check_dispatch()
                .map_err(|error| error.into_http())?;
        }
        let dispatch = dispatch.as_ref().map_or_else(
            || HttpDispatch {
                session: session_id.clone(),
                version: None,
                headers: custom_headers.clone(),
            },
            |dispatch| dispatch(),
        );
        let body = serde_json::to_vec(message)
            .map_err(|_| client_error(PiHttpClientError::protocol("Invalid MCP JSON request")))?;
        let discover_unattached =
            discover && dispatch.session.is_none() && !has_session_header(&dispatch.headers);
        let version = dispatch.version.clone();
        let observer = session_observer.clone().map(|observer| {
            Arc::new(move |metadata: &backend::HttpMetadata| {
                if let Some(session) = metadata.session.as_deref() {
                    observer(session, version.as_ref());
                }
            }) as Arc<dyn Fn(&backend::HttpMetadata) + Send + Sync>
        });
        let response = client
            .backend()
            .post_bytes(&backend::BytePostRequest {
                uri: uri.clone(),
                body: Arc::from(body),
                session: dispatch.session,
                token: auth_token,
                headers: dispatch.headers,
                max_event_bytes: *max_sse_event_size,
                requires_reply: wants_reply,
                discover_unattached,
                metadata_observer: observer,
            })
            .await
            .map_err(backend_error)?;
        Ok(match response {
            backend::BytePostResponse::Accepted(metadata) => {
                PostResponse::Accepted(metadata.session)
            }
            backend::BytePostResponse::Json(body, metadata) => PostResponse::Json(
                JsonMessages(compat_json_body(body.as_bytes())?),
                metadata.session,
            ),
            backend::BytePostResponse::Sse(body, metadata) => {
                PostResponse::Sse(compat_sse_stream(body), metadata.session)
            }
        })
    }
}

fn compat_json_body(bytes: &[u8]) -> Result<serde_json::Value, HttpError> {
    let bytes = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(bytes);
    serde_json::from_str(&String::from_utf8_lossy(bytes))
        .map_err(|_| client_error(PiHttpClientError::protocol("Invalid MCP JSON response")))
}
