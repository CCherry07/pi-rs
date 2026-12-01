use std::hash::{Hash, Hasher};
use std::sync::Arc;

#[cfg(test)]
use pi_core::json::JsonKind;
use serde_json::value::RawValue;

use super::codec::McpProtocolError;

#[derive(Clone, Debug)]
#[allow(dead_code)]
pub(crate) struct McpEnvelope(Arc<RawValue>);

impl McpEnvelope {
    pub(crate) fn new(document: Arc<RawValue>) -> Self {
        Self(document)
    }
    #[cfg(test)]
    pub(crate) fn as_bytes(&self) -> &[u8] {
        self.0.get().as_bytes()
    }
}

#[derive(Clone, Debug)]
pub(crate) enum McpRequestId {
    String {
        value: String,
        numeric_value: Option<i64>,
        raw: Arc<RawValue>,
    },
    Number {
        value: i64,
        raw: Arc<RawValue>,
    },
}

impl PartialEq for McpRequestId {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::String { value: left, .. }, Self::String { value: right, .. }) => left == right,
            (Self::Number { value: left, .. }, Self::Number { value: right, .. }) => left == right,
            _ => false,
        }
    }
}
impl Eq for McpRequestId {}
impl Hash for McpRequestId {
    fn hash<H: Hasher>(&self, state: &mut H) {
        match self {
            Self::String { value, .. } => {
                0_u8.hash(state);
                value.hash(state);
            }
            Self::Number { value, .. } => {
                1_u8.hash(state);
                value.hash(state);
            }
        }
    }
}

impl McpRequestId {
    pub(crate) fn as_bytes(&self) -> &[u8] {
        match self {
            Self::String { raw, .. } | Self::Number { raw, .. } => raw.get().as_bytes(),
        }
    }
    pub(crate) fn raw(&self) -> &Arc<RawValue> {
        match self {
            Self::String { raw, .. } | Self::Number { raw, .. } => raw,
        }
    }
    #[cfg(test)]
    pub(crate) fn kind(&self) -> JsonKind {
        match self {
            Self::String { .. } => JsonKind::String,
            Self::Number { .. } => JsonKind::Number,
        }
    }
    #[cfg(test)]
    pub(crate) fn string_value(&self) -> Option<&str> {
        match self {
            Self::String { value, .. } => Some(value),
            _ => None,
        }
    }
    #[cfg(test)]
    pub(crate) fn number_value(&self) -> Option<i64> {
        match self {
            Self::Number { value, .. } => Some(*value),
            _ => None,
        }
    }
    pub(crate) fn matches_response(&self, response: &Self) -> bool {
        self == response
            || matches!((self, response),
            (Self::Number { value, .. }, Self::String { numeric_value: Some(response), .. }) if value == response)
    }
}

#[derive(Clone, Debug)]
pub(crate) struct McpErrorData {
    raw: Arc<RawValue>,
    code: i32,
    message: String,
    #[allow(dead_code)]
    data: Option<Arc<RawValue>>,
}

impl McpErrorData {
    pub(crate) fn new(
        raw: Arc<RawValue>,
        code: i32,
        message: String,
        data: Option<Arc<RawValue>>,
    ) -> Self {
        Self {
            raw,
            code,
            message,
            data,
        }
    }
    pub(crate) fn raw(&self) -> &Arc<RawValue> {
        &self.raw
    }
    pub(crate) fn code(&self) -> i32 {
        self.code
    }
    pub(crate) fn message(&self) -> &str {
        &self.message
    }
    #[cfg(test)]
    pub(crate) fn data(&self) -> Option<&Arc<RawValue>> {
        self.data.as_ref()
    }
}

#[derive(Clone, Debug)]
pub(crate) enum McpIncoming {
    Request {
        #[allow(dead_code)]
        envelope: McpEnvelope,
        id: McpRequestId,
        method: String,
        params: Option<Arc<RawValue>>,
    },
    Notification {
        #[allow(dead_code)]
        envelope: McpEnvelope,
        method: String,
        params: Option<Arc<RawValue>>,
    },
    Response {
        #[allow(dead_code)]
        envelope: McpEnvelope,
        id: McpRequestId,
        result: Arc<RawValue>,
    },
    Error {
        #[allow(dead_code)]
        envelope: McpEnvelope,
        id: Option<McpRequestId>,
        error: McpErrorData,
    },
    Batch {
        #[allow(dead_code)]
        envelope: McpEnvelope,
        messages: Vec<McpIncoming>,
        terminal_error: Option<McpProtocolError>,
    },
}

impl McpIncoming {
    #[cfg(test)]
    pub(crate) fn envelope(&self) -> &McpEnvelope {
        match self {
            Self::Request { envelope, .. }
            | Self::Notification { envelope, .. }
            | Self::Response { envelope, .. }
            | Self::Error { envelope, .. }
            | Self::Batch { envelope, .. } => envelope,
        }
    }
}
