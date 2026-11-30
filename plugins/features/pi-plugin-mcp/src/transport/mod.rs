use std::sync::Arc;
use std::time::Duration;

use pi_core::json::{JsonBudget, JsonPolicy, JsonWriter};

pub(crate) use crate::peer::{InboundAdmission, McpResponseOrigin};
use crate::peer::{McpOutbound, McpPeerError};
use crate::protocol::{McpIncoming, McpRequestId};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

const MIB: u64 = 1024 * 1024;

static MCP_TRANSPORT_JSON: JsonPolicy = JsonPolicy::new(
    "mcp.transport.output",
    16 * MIB,
    16 * MIB,
    Duration::from_secs(30),
);

#[derive(Debug)]
pub(crate) struct McpTransportIncoming {
    pub(crate) message: McpIncoming,
    pub(crate) associated_request: Option<McpRequestId>,
    pub(crate) authority: Option<CancellationToken>,
    pub(crate) admission: Option<oneshot::Sender<Result<InboundAdmission, McpPeerError>>>,
    pub(crate) origin: Option<McpResponseOrigin>,
}

impl McpTransportIncoming {
    pub(crate) fn associated(message: McpIncoming, request: McpRequestId) -> Self {
        Self {
            message,
            associated_request: Some(request),
            authority: None,
            admission: None,
            origin: None,
        }
    }

    pub(crate) fn unassociated(message: McpIncoming) -> Self {
        Self {
            message,
            associated_request: None,
            authority: None,
            admission: None,
            origin: None,
        }
    }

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
            Self {
                message,
                associated_request,
                authority: Some(authority),
                admission: Some(admission),
                origin,
            },
            receiver,
        )
    }
}

impl From<McpIncoming> for McpTransportIncoming {
    fn from(message: McpIncoming) -> Self {
        Self::unassociated(message)
    }
}

pub(crate) fn encode_outbound(outbound: &McpOutbound) -> Result<Arc<[u8]>, McpPeerError> {
    let budget = JsonBudget::start(&MCP_TRANSPORT_JSON, None)
        .map_err(|error| McpPeerError::Protocol(error.to_string()))?;
    let mut writer = JsonWriter::new(budget);
    writer.begin_object().map_err(protocol_error)?;
    writer.member_name("jsonrpc").map_err(protocol_error)?;
    writer.string("2.0").map_err(protocol_error)?;
    match outbound {
        McpOutbound::Request {
            id, method, params, ..
        } => {
            write_id(&mut writer, id)?;
            write_method_params(&mut writer, method, params.as_ref())?;
        }
        McpOutbound::Notification { method, params } => {
            write_method_params(&mut writer, method, params.as_ref())?;
        }
        McpOutbound::Response { id, result, .. } => {
            write_id(&mut writer, id)?;
            writer.member_name("result").map_err(protocol_error)?;
            writer.raw_value(result.root()).map_err(protocol_error)?;
        }
        McpOutbound::Error { id, error, .. } => {
            write_id(&mut writer, id)?;
            writer.member_name("error").map_err(protocol_error)?;
            writer.begin_object().map_err(protocol_error)?;
            writer.member_name("code").map_err(protocol_error)?;
            writer
                .number_lexeme(&error.code().to_string())
                .map_err(protocol_error)?;
            writer.member_name("message").map_err(protocol_error)?;
            writer.string(error.message()).map_err(protocol_error)?;
            if let Some(data) = error.data() {
                writer.member_name("data").map_err(protocol_error)?;
                writer.raw_value(data.root()).map_err(protocol_error)?;
            }
            writer.end_object().map_err(protocol_error)?;
        }
    }
    writer.end_object().map_err(protocol_error)?;
    let document = writer.finish().map_err(protocol_error)?;
    Ok(Arc::from(document.as_value_bytes()))
}

fn write_id(
    writer: &mut JsonWriter,
    id: &crate::protocol::McpRequestId,
) -> Result<(), McpPeerError> {
    writer.member_name("id").map_err(protocol_error)?;
    writer.raw_value(id.raw().root()).map_err(protocol_error)
}

fn write_method_params(
    writer: &mut JsonWriter,
    method: &str,
    params: Option<&pi_core::json::JsonDocument>,
) -> Result<(), McpPeerError> {
    writer.member_name("method").map_err(protocol_error)?;
    writer.string(method).map_err(protocol_error)?;
    if let Some(params) = params {
        writer.member_name("params").map_err(protocol_error)?;
        writer.raw_value(params.root()).map_err(protocol_error)?;
    }
    Ok(())
}

fn protocol_error(error: pi_core::json::JsonError) -> McpPeerError {
    McpPeerError::Protocol(error.to_string())
}

mod http;
mod http_auth;
#[cfg(test)]
mod m8_parity;
mod stdio;
#[cfg(test)]
#[path = "../../tests/support/mod.rs"]
mod test_support;
#[cfg(test)]
mod tests;
