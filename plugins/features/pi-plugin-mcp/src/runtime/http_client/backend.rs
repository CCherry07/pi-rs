use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use futures::stream::BoxStream;
use http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header};

pub(super) const MAX_JSON_BYTES: usize = 16 * 1024 * 1024;
const SESSION_HEADER: &str = "mcp-session-id";
const PROTOCOL_HEADER: &str = "mcp-protocol-version";

use super::sse::SseError;

pub(crate) type HttpStream = BoxStream<'static, Result<sse_stream::Sse, SseError>>;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct HttpMetadata {
    pub(crate) session: Option<String>,
    pub(crate) protocol: Option<String>,
}

pub(crate) type HttpMetadataObserver = Arc<dyn Fn(&HttpMetadata) + Send + Sync>;

#[derive(Clone, Debug)]
pub(crate) struct BoundedHttpBody(Arc<[u8]>);

impl BoundedHttpBody {
    pub(crate) fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

pub(crate) struct BytePostRequest {
    pub(crate) uri: Arc<str>,
    pub(crate) body: Arc<[u8]>,
    pub(crate) session: Option<Arc<str>>,
    pub(crate) token: Option<String>,
    pub(crate) headers: HashMap<HeaderName, HeaderValue>,
    pub(crate) max_event_bytes: usize,
    pub(crate) requires_reply: bool,
    pub(crate) discover_unattached: bool,
    pub(crate) metadata_observer: Option<HttpMetadataObserver>,
}

pub(crate) struct ByteStreamRequest {
    pub(crate) uri: Arc<str>,
    pub(crate) session: Option<Arc<str>>,
    pub(crate) cursor: Option<String>,
    pub(crate) token: Option<String>,
    pub(crate) headers: HashMap<HeaderName, HeaderValue>,
    pub(crate) max_event_bytes: usize,
    pub(crate) metadata_observer: Option<HttpMetadataObserver>,
}

pub(crate) struct ByteDeleteRequest {
    pub(crate) uri: Arc<str>,
    pub(crate) session: Arc<str>,
    pub(crate) token: Option<String>,
    pub(crate) headers: HashMap<HeaderName, HeaderValue>,
}

pub(crate) enum BytePostResponse {
    Accepted(#[allow(dead_code)] HttpMetadata),
    Json(BoundedHttpBody, HttpMetadata),
    Sse(HttpStream, HttpMetadata),
}

pub(crate) struct StreamResponse {
    pub(crate) body: HttpStream,
    pub(crate) metadata: HttpMetadata,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum HttpBackendError {
    #[error("MCP HTTP request failed")]
    Request(#[source] reqwest::Error),
    #[error("Invalid MCP HTTP header")]
    InvalidHeader,
    #[error("MCP authentication rejected (HTTP {status})")]
    Authentication {
        status: StatusCode,
        challenge: Option<String>,
        insufficient_scope: bool,
    },
    #[error("MCP session expired")]
    SessionExpired,
    #[error("MCP HTTP response status {status}")]
    Status {
        status: StatusCode,
        discover_rejection: bool,
    },
    #[error("MCP request accepted without a response")]
    MissingReply,
    #[error("Unsupported MCP response content type")]
    UnsupportedContentType,
    #[error("MCP {kind} exceeded {limit} bytes")]
    BodyLimit { kind: &'static str, limit: usize },
}

impl HttpBackendError {
    #[cfg(test)]
    pub(crate) fn status(&self) -> Option<StatusCode> {
        match self {
            Self::Request(error) => error.status(),
            Self::Authentication { status, .. } | Self::Status { status, .. } => Some(*status),
            _ => None,
        }
    }
}

#[derive(Clone, Default)]
pub(crate) struct HttpBackend(reqwest::Client);

impl HttpBackend {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) async fn post_bytes(
        &self,
        request: &BytePostRequest,
    ) -> Result<BytePostResponse, HttpBackendError> {
        let session_attached = request
            .session
            .as_deref()
            .is_some_and(|session| !session.is_empty());
        let response = self
            .build_request(
                Method::POST,
                &request.uri,
                request.session.as_deref(),
                None,
                request.token.as_deref(),
                request.headers.clone(),
            )?
            .body(request.body.as_ref().to_vec())
            .send()
            .await
            .map_err(HttpBackendError::Request)?;
        classify_status(&response, session_attached, request.discover_unattached)?;
        let metadata = response_metadata(&response);
        if let Some(observer) = &request.metadata_observer {
            observer(&metadata);
        }
        if !request.requires_reply {
            return Ok(BytePostResponse::Accepted(metadata));
        }
        if matches!(
            response.status(),
            StatusCode::ACCEPTED | StatusCode::NO_CONTENT
        ) {
            return Err(HttpBackendError::MissingReply);
        }
        match response_media_type(&response).as_deref() {
            Some("application/json") => Ok(BytePostResponse::Json(
                read_bounded_body(response, MAX_JSON_BYTES, "JSON response").await?,
                metadata,
            )),
            Some("text/event-stream") => Ok(BytePostResponse::Sse(
                super::sse::bounded(response, request.max_event_bytes),
                metadata,
            )),
            _ => Err(HttpBackendError::UnsupportedContentType),
        }
    }

    pub(crate) async fn open_sse(
        &self,
        request: &ByteStreamRequest,
    ) -> Result<StreamResponse, HttpBackendError> {
        let session_attached = request
            .session
            .as_deref()
            .is_some_and(|session| !session.is_empty());
        let response = self
            .build_request(
                Method::GET,
                &request.uri,
                request.session.as_deref(),
                request.cursor.as_deref(),
                request.token.as_deref(),
                request.headers.clone(),
            )?
            .send()
            .await
            .map_err(HttpBackendError::Request)?;
        classify_status(&response, session_attached, false)?;
        let metadata = response_metadata(&response);
        if let Some(observer) = &request.metadata_observer {
            observer(&metadata);
        }
        if response_media_type(&response).as_deref() != Some("text/event-stream") {
            return Err(HttpBackendError::UnsupportedContentType);
        }
        Ok(StreamResponse {
            body: super::sse::bounded(response, request.max_event_bytes),
            metadata,
        })
    }

    pub(crate) async fn delete_bytes(
        &self,
        request: &ByteDeleteRequest,
    ) -> Result<(), HttpBackendError> {
        let request = self.build_request(
            Method::DELETE,
            &request.uri,
            Some(&request.session),
            None,
            request.token.as_deref(),
            request.headers.clone(),
        )?;
        request
            .timeout(Duration::from_secs(1))
            .send()
            .await
            .map(drop)
            .map_err(HttpBackendError::Request)
    }

    pub(crate) fn build_request(
        &self,
        method: Method,
        uri: &str,
        session: Option<&str>,
        cursor: Option<&str>,
        token: Option<&str>,
        custom: HashMap<HeaderName, HeaderValue>,
    ) -> Result<reqwest::RequestBuilder, HttpBackendError> {
        let mut headers: HeaderMap = custom.into_iter().collect();
        if method == Method::POST {
            headers.insert(
                header::ACCEPT,
                HeaderValue::from_static("application/json, text/event-stream"),
            );
            headers.insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            );
        } else if method == Method::GET {
            headers.insert(
                header::ACCEPT,
                HeaderValue::from_static("text/event-stream"),
            );
        }
        if let Some(session) = session.filter(|session| !session.is_empty()) {
            insert_owned_header(&mut headers, SESSION_HEADER, session)?;
        }
        if let Some(cursor) = cursor {
            insert_owned_header(&mut headers, "last-event-id", cursor)?;
        }
        if let Some(token) = token.filter(|token| !token.is_empty()) {
            insert_owned_header(&mut headers, "authorization", &format!("Bearer {token}"))?;
        }
        Ok(self.0.request(method, uri).headers(headers))
    }
}

fn insert_owned_header(
    headers: &mut HeaderMap,
    name: &'static str,
    value: &str,
) -> Result<(), HttpBackendError> {
    let mut value = HeaderValue::from_str(value).map_err(|_| HttpBackendError::InvalidHeader)?;
    value.set_sensitive(true);
    headers.insert(HeaderName::from_static(name), value);
    Ok(())
}

fn classify_status(
    response: &reqwest::Response,
    session_attached: bool,
    discover_unattached: bool,
) -> Result<(), HttpBackendError> {
    let status = response.status();
    if status.is_success() {
        return Ok(());
    }
    let challenge = response
        .headers()
        .get(header::WWW_AUTHENTICATE)
        .map(|value| String::from_utf8_lossy(value.as_bytes()).into_owned());
    if status == StatusCode::UNAUTHORIZED
        || (status == StatusCode::FORBIDDEN && challenge.as_deref().is_some_and(scope_challenge))
    {
        return Err(HttpBackendError::Authentication {
            status,
            insufficient_scope: challenge
                .as_deref()
                .is_some_and(observed_insufficient_scope),
            challenge,
        });
    }
    if status == StatusCode::NOT_FOUND && session_attached {
        return Err(HttpBackendError::SessionExpired);
    }
    Err(HttpBackendError::Status {
        status,
        discover_rejection: discover_unattached
            && matches!(status, StatusCode::BAD_REQUEST | StatusCode::NOT_FOUND),
    })
}

fn response_metadata(response: &reqwest::Response) -> HttpMetadata {
    HttpMetadata {
        session: response
            .headers()
            .get(SESSION_HEADER)
            .and_then(|value| value.to_str().ok())
            .filter(|value| !value.is_empty())
            .map(str::to_owned),
        protocol: response
            .headers()
            .get(PROTOCOL_HEADER)
            .and_then(|value| value.to_str().ok())
            .filter(|value| !value.is_empty())
            .map(str::to_owned),
    }
}

fn response_media_type(response: &reqwest::Response) -> Option<String> {
    response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(|value| {
            value
                .split(';')
                .next()
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase()
        })
}

async fn read_bounded_body(
    mut response: reqwest::Response,
    limit: usize,
    kind: &'static str,
) -> Result<BoundedHttpBody, HttpBackendError> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(HttpBackendError::Request)? {
        if chunk.len() > limit.saturating_sub(bytes.len()) {
            return Err(HttpBackendError::BodyLimit { kind, limit });
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(BoundedHttpBody(Arc::from(bytes)))
}

pub(super) fn scope_challenge(header: &str) -> bool {
    let lower = header.to_ascii_lowercase();
    lower.match_indices("error=").any(|(offset, _)| {
        let boundary =
            offset == 0 || lower[..offset].ends_with(|c: char| c.is_whitespace() || c == ',');
        let value = lower[offset + "error=".len()..]
            .strip_prefix('"')
            .unwrap_or(&lower[offset + "error=".len()..]);
        boundary && value.starts_with("insufficient_scope")
    })
}

pub(super) fn observed_insufficient_scope(header: &str) -> bool {
    let scheme = header.split_whitespace().next().unwrap_or_default();
    if !scheme.eq_ignore_ascii_case("bearer") && !scheme.eq_ignore_ascii_case("dpop") {
        return false;
    }
    let lower = header.to_ascii_lowercase();
    for (offset, _) in lower.match_indices("error=") {
        if offset != 0 && !header[..offset].ends_with(|c: char| c.is_whitespace() || c == ',') {
            continue;
        }
        let value = &header[offset + "error=".len()..];
        if let Some(quoted) = value.strip_prefix('"')
            && let Some(end) = quoted.find('"')
        {
            return &quoted[..end] == "insufficient_scope";
        }
        let end = value
            .find(|c: char| c.is_whitespace() || c == ',')
            .unwrap_or(value.len());
        if end > 0 {
            return &value[..end] == "insufficient_scope";
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use axum::body::Body;
    use axum::http::{HeaderValue, StatusCode, header};
    use axum::response::Response;

    use super::{BytePostRequest, BytePostResponse, HttpBackend};

    #[tokio::test]
    async fn post_bytes_returns_flat_bounded_json_and_metadata() {
        static CRYPTO: std::sync::Once = std::sync::Once::new();
        CRYPTO.call_once(|| {
            let _ = rustls::crypto::ring::default_provider().install_default();
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let uri: Arc<str> = Arc::from(format!("http://{}/mcp", listener.local_addr().unwrap()));
        let raw = vec![0xef, 0xbb, 0xbf, b'{', b'"', b'x', b'"', b':', 0xff, b'}'];
        let expected = raw.clone();
        let router = axum::Router::new().route(
            "/mcp",
            axum::routing::post(move || {
                let raw = raw.clone();
                async move {
                    let mut response = Response::new(Body::from(raw));
                    *response.status_mut() = StatusCode::OK;
                    response.headers_mut().insert(
                        header::CONTENT_TYPE,
                        HeaderValue::from_static("application/json"),
                    );
                    response.headers_mut().insert(
                        "mcp-session-id",
                        HeaderValue::from_static("session-from-headers"),
                    );
                    response
                }
            }),
        );
        let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let response = HttpBackend::new()
            .post_bytes(&BytePostRequest {
                uri,
                body: Arc::from(br#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#.as_slice()),
                session: None,
                token: None,
                headers: HashMap::new(),
                max_event_bytes: 1024,
                requires_reply: true,
                discover_unattached: false,
                metadata_observer: None,
            })
            .await
            .unwrap();
        let BytePostResponse::Json(body, metadata) = response else {
            panic!("expected JSON bytes");
        };
        assert_eq!(body.as_bytes(), expected);
        assert_eq!(metadata.session.as_deref(), Some("session-from-headers"));
        task.abort();
    }
}
