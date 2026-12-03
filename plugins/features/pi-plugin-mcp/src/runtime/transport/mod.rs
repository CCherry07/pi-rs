use serde_json::value::RawValue;
use std::sync::Arc;

pub(crate) use crate::peer::{InboundAdmission, McpResponseOrigin};
use crate::peer::{McpOutbound, McpPeerError};
use crate::protocol::{McpIncoming, McpRequestId};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

#[derive(Debug)]
pub(crate) enum McpTransportIncoming {
    Message {
        message: McpIncoming,
        associated_request: Option<McpRequestId>,
        authority: Option<CancellationToken>,
        admission: Option<oneshot::Sender<Result<InboundAdmission, McpPeerError>>>,
        origin: Option<McpResponseOrigin>,
    },
    RequestFailure {
        request: McpRequestId,
        error: McpPeerError,
    },
}

impl McpTransportIncoming {
    #[cfg(test)]
    pub(crate) fn associated(message: McpIncoming, request: McpRequestId) -> Self {
        Self::Message {
            message,
            associated_request: Some(request),
            authority: None,
            admission: None,
            origin: None,
        }
    }

    pub(crate) fn unassociated(message: McpIncoming) -> Self {
        Self::Message {
            message,
            associated_request: None,
            authority: None,
            admission: None,
            origin: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn authoritative(
        message: McpIncoming,
        associated_request: Option<McpRequestId>,
        authority: CancellationToken,
        origin: Option<McpResponseOrigin>,
    ) -> (
        Self,
        oneshot::Receiver<Result<InboundAdmission, McpPeerError>>,
    ) {
        let (admission, receiver) = oneshot::channel();
        (
            Self::Message {
                message,
                associated_request,
                authority: Some(authority),
                admission: Some(admission),
                origin,
            },
            receiver,
        )
    }

    pub(crate) fn request_failure(request: McpRequestId, error: McpPeerError) -> Self {
        Self::RequestFailure { request, error }
    }
}

impl From<McpIncoming> for McpTransportIncoming {
    fn from(message: McpIncoming) -> Self {
        Self::unassociated(message)
    }
}

pub(crate) fn encode_outbound(outbound: &McpOutbound) -> Result<Arc<[u8]>, McpPeerError> {
    use serde::ser::SerializeMap;
    use serde::{Serialize, Serializer};

    struct Outbound<'a>(&'a McpOutbound);
    impl Serialize for Outbound<'_> {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            let mut map = serializer.serialize_map(None)?;
            map.serialize_entry("jsonrpc", "2.0")?;
            match self.0 {
                McpOutbound::Request {
                    id, method, params, ..
                } => {
                    map.serialize_entry("id", id.raw())?;
                    map.serialize_entry("method", method)?;
                    if let Some(params) = params {
                        map.serialize_entry("params", params)?;
                    }
                }
                McpOutbound::Notification { method, params } => {
                    map.serialize_entry("method", method)?;
                    if let Some(params) = params {
                        map.serialize_entry("params", params)?;
                    }
                }
                McpOutbound::Response { id, result, .. } => {
                    map.serialize_entry("id", id.raw())?;
                    map.serialize_entry("result", result)?;
                }
                McpOutbound::Error { id, error, .. } => {
                    #[derive(Serialize)]
                    struct Error<'a> {
                        code: i32,
                        message: &'a str,
                        #[serde(skip_serializing_if = "Option::is_none")]
                        data: Option<&'a RawValue>,
                    }
                    map.serialize_entry("id", id.raw())?;
                    map.serialize_entry(
                        "error",
                        &Error {
                            code: error.code(),
                            message: error.message(),
                            data: error.data().map(AsRef::as_ref),
                        },
                    )?;
                }
            }
            map.end()
        }
    }

    let bytes = serde_json::to_vec(&Outbound(outbound))
        .map_err(|error| McpPeerError::Protocol(error.to_string()))?;
    Ok(Arc::from(bytes))
}

mod http;
mod http_auth;
#[cfg(test)]
mod m8_parity;
mod stdio;
pub(crate) use http::HttpTransport;
#[cfg(test)]
pub(crate) use http_auth::{HttpAuth, OAuthAuth, ProviderAuth};
pub(crate) use stdio::StdioTransport;
#[cfg(test)]
#[path = "../../../tests/support/mod.rs"]
mod test_support;
#[cfg(test)]
mod tests;
