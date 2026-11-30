use std::hash::{Hash, Hasher};

use pi_core::json::{JsonDocument, JsonKind};

use super::codec::McpProtocolError;

/// One exact validated MCP JSON-RPC envelope.
#[derive(Clone, Debug)]
pub(crate) struct McpEnvelope(JsonDocument);

impl McpEnvelope {
    pub(crate) fn new(document: JsonDocument) -> Self {
        Self(document)
    }

    pub(crate) fn document(&self) -> &JsonDocument {
        &self.0
    }

    pub(crate) fn as_bytes(&self) -> &[u8] {
        self.0.as_document_bytes()
    }
}

/// A JSON-RPC request identifier retaining its exact string or number token.
#[derive(Clone, Debug)]
pub(crate) enum McpRequestId {
    String {
        value: String,
        numeric_value: Option<i64>,
        raw: JsonDocument,
    },
    Number {
        value: i64,
        raw: JsonDocument,
    },
}

impl PartialEq for McpRequestId {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::String { value: left, .. }, Self::String { value: right, .. }) => left == right,
            (Self::Number { value: left, .. }, Self::Number { value: right, .. }) => left == right,
            (Self::String { .. }, Self::Number { .. })
            | (Self::Number { .. }, Self::String { .. }) => false,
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
            Self::String { raw, .. } | Self::Number { raw, .. } => raw.as_value_bytes(),
        }
    }

    pub(crate) fn raw(&self) -> &JsonDocument {
        match self {
            Self::String { raw, .. } | Self::Number { raw, .. } => raw,
        }
    }

    pub(crate) fn kind(&self) -> JsonKind {
        match self {
            Self::String { .. } => JsonKind::String,
            Self::Number { .. } => JsonKind::Number,
        }
    }

    pub(crate) fn string_value(&self) -> Option<&str> {
        match self {
            Self::String { value, .. } => Some(value),
            Self::Number { .. } => None,
        }
    }

    pub(crate) fn number_value(&self) -> Option<i64> {
        match self {
            Self::String { .. } => None,
            Self::Number { value, .. } => Some(*value),
        }
    }

    /// Mirrors the current MCP SDK correlation rule: equal identifiers match,
    /// and a numeric request also accepts the same integer returned as a string.
    pub(crate) fn matches_response(&self, response: &Self) -> bool {
        self == response
            || matches!(
                (self, response),
                (
                    Self::Number { value, .. },
                    Self::String {
                        numeric_value: Some(response),
                        ..
                    }
                ) if value == response
            )
    }
}

/// Shallow typed JSON-RPC error head with open-ended data retained raw.
#[derive(Clone, Debug)]
pub(crate) struct McpErrorData {
    raw: JsonDocument,
    code: i32,
    message: String,
    data: Option<JsonDocument>,
}

impl McpErrorData {
    pub(crate) fn new(
        raw: JsonDocument,
        code: i32,
        message: String,
        data: Option<JsonDocument>,
    ) -> Self {
        Self {
            raw,
            code,
            message,
            data,
        }
    }

    pub(crate) fn raw(&self) -> &JsonDocument {
        &self.raw
    }

    pub(crate) fn code(&self) -> i32 {
        self.code
    }

    pub(crate) fn message(&self) -> &str {
        &self.message
    }

    pub(crate) fn data(&self) -> Option<&JsonDocument> {
        self.data.as_ref()
    }
}

/// One shallowly routed incoming MCP JSON-RPC message.
#[derive(Clone, Debug)]
pub(crate) enum McpIncoming {
    Request {
        envelope: McpEnvelope,
        id: McpRequestId,
        method: String,
        params: Option<JsonDocument>,
    },
    Notification {
        envelope: McpEnvelope,
        method: String,
        params: Option<JsonDocument>,
    },
    Response {
        envelope: McpEnvelope,
        id: McpRequestId,
        result: JsonDocument,
    },
    Error {
        envelope: McpEnvelope,
        id: Option<McpRequestId>,
        error: McpErrorData,
    },
    Batch {
        envelope: McpEnvelope,
        /// Valid semantic prefix, in wire order.
        messages: Vec<McpIncoming>,
        /// First rejected member. Members after it are intentionally not decoded.
        terminal_error: Option<McpProtocolError>,
    },
}

impl McpIncoming {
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
