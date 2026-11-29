mod codec;
mod model;

#[allow(unused_imports)] // Re-exported now for the private Task 8/9 consumers.
pub(crate) use codec::{
    McpProtocolCodec, McpProtocolError, McpProtocolLimits, McpProtocolPolicies,
};
#[allow(unused_imports)] // Re-exported now for the private Task 8/9 consumers.
pub(crate) use model::{McpEnvelope, McpErrorData, McpIncoming, McpRequestId};

#[cfg(test)]
mod tests;
