use super::backend::{
    ByteDeleteRequest, BytePostRequest, BytePostResponse, ByteStreamRequest, HttpBackend,
    HttpBackendError, HttpMetadata, HttpStream, StreamResponse,
};
use crate::protocol::{McpIncoming, McpProtocolCodec, McpProtocolError};

pub(crate) enum RawPostResponse {
    Accepted,
    Json(Box<McpIncoming>, HttpMetadata),
    Sse(HttpStream, HttpMetadata),
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum RawHttpError {
    #[error(transparent)]
    Backend(#[from] HttpBackendError),
    #[error(transparent)]
    Protocol(#[from] McpProtocolError),
}

#[derive(Clone)]
pub(crate) struct RawHttpClient {
    backend: HttpBackend,
    codec: McpProtocolCodec,
}

impl RawHttpClient {
    pub(crate) fn new() -> Self {
        Self {
            backend: HttpBackend::new(),
            codec: McpProtocolCodec::standard(),
        }
    }

    pub(crate) async fn post(
        &self,
        request: BytePostRequest,
    ) -> Result<RawPostResponse, RawHttpError> {
        Ok(match self.backend.post_bytes(&request).await? {
            BytePostResponse::Accepted(_) => RawPostResponse::Accepted,
            BytePostResponse::Json(body, metadata) => RawPostResponse::Json(
                Box::new(self.codec.decode(body.as_bytes().to_vec())?),
                metadata,
            ),
            BytePostResponse::Sse(body, metadata) => RawPostResponse::Sse(body, metadata),
        })
    }

    pub(crate) async fn open_stream(
        &self,
        request: ByteStreamRequest,
    ) -> Result<StreamResponse, RawHttpError> {
        self.backend.open_sse(&request).await.map_err(Into::into)
    }

    pub(crate) async fn delete(&self, request: ByteDeleteRequest) {
        let _ = self.backend.delete_bytes(&request).await;
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use axum::body::Body;
    use axum::http::{HeaderValue, StatusCode, header};
    use axum::response::Response;

    use super::{RawHttpClient, RawPostResponse};
    use crate::http_client::backend::BytePostRequest;

    #[tokio::test]
    async fn invalid_utf8_and_bom_are_validated_by_the_raw_codec() {
        static CRYPTO: std::sync::Once = std::sync::Once::new();
        CRYPTO.call_once(|| {
            let _ = rustls::crypto::ring::default_provider().install_default();
        });
        for raw in [
            vec![0xef, 0xbb, 0xbf, b'{', b'}'],
            vec![b'{', b'"', b'x', b'"', b':', 0xff, b'}'],
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let uri: Arc<str> = Arc::from(format!("http://{}/mcp", listener.local_addr().unwrap()));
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
                        response
                    }
                }),
            );
            let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
            let result = RawHttpClient::new()
                .post(BytePostRequest {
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
                .await;
            assert!(result.is_err());
            assert!(!matches!(result, Ok(RawPostResponse::Json(..))));
            task.abort();
        }
    }
}
