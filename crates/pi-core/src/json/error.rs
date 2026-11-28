use std::fmt::{Display, Formatter};

use super::document::JsonKind;

/// Stable categories for malformed JSON syntax.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JsonSyntaxCode {
    /// The document or current value ended before it was complete.
    UnexpectedEof,
    /// A token was not permitted at its current location.
    UnexpectedToken,
    /// A JSON number did not use valid JSON number syntax.
    InvalidNumber,
    /// A JSON string or escape sequence was invalid.
    InvalidString,
    /// Non-whitespace data followed the one accepted top-level value.
    TrailingData,
}

/// Stable JSON failure categories exposed by `pi-core`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JsonErrorKind {
    /// A shared source range was reversed, overflowed, or exceeded its source.
    InvalidRange,
    /// The document contains invalid UTF-8.
    InvalidUtf8,
    /// The document contains malformed JSON syntax.
    Syntax(JsonSyntaxCode),
    /// The input-byte policy was exceeded.
    InputLimitExceeded {
        /// Owning policy name.
        policy: &'static str,
        /// Maximum admitted input bytes.
        limit: u64,
    },
    /// The output-byte policy was exceeded.
    OutputLimitExceeded {
        /// Owning policy name.
        policy: &'static str,
        /// Maximum admitted output bytes.
        limit: u64,
    },
    /// The deterministic work policy was exceeded.
    WorkLimitExceeded {
        /// Owning policy name.
        policy: &'static str,
        /// Maximum admitted work units.
        limit: u64,
    },
    /// The cooperative deadline elapsed.
    DeadlineExceeded {
        /// Owning policy name.
        policy: &'static str,
    },
    /// A JSON value did not have the required type.
    TypeMismatch {
        /// Required JSON kind.
        expected: JsonKind,
        /// Actual JSON kind.
        actual: JsonKind,
    },
    /// A required object field was absent.
    MissingField {
        /// Missing field name.
        name: String,
    },
    /// An object field occurred more than its semantic policy permits.
    DuplicateField {
        /// Duplicate field name.
        name: String,
    },
    /// A number could not be represented by the requested scalar type.
    NumberOutOfRange,
    /// A writer operation violated JSON grammar or writer state.
    InvalidWriterState,
    /// An edit was malformed or overlapped another edit.
    InvalidEdit,
    /// The requested transformation is intentionally unsupported.
    UnsupportedTransform,
}

/// Backend-neutral JSON error with an optional byte offset.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JsonError {
    /// Stable failure category.
    pub kind: JsonErrorKind,
    /// Byte offset within the supplied document range, when known.
    pub offset: Option<u64>,
}

impl JsonError {
    pub(crate) const fn new(kind: JsonErrorKind, offset: Option<u64>) -> Self {
        Self { kind, offset }
    }
}

impl Display for JsonError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        match &self.kind {
            JsonErrorKind::InvalidRange => write!(formatter, "invalid JSON source range")?,
            JsonErrorKind::InvalidUtf8 => write!(formatter, "invalid UTF-8 in JSON document")?,
            JsonErrorKind::Syntax(code) => write!(formatter, "invalid JSON syntax ({code:?})")?,
            JsonErrorKind::InputLimitExceeded { policy, limit } => write!(
                formatter,
                "JSON input exceeds policy {policy} limit of {limit} bytes"
            )?,
            JsonErrorKind::OutputLimitExceeded { policy, limit } => write!(
                formatter,
                "JSON output exceeds policy {policy} limit of {limit} bytes"
            )?,
            JsonErrorKind::WorkLimitExceeded { policy, limit } => write!(
                formatter,
                "JSON work exceeds policy {policy} limit of {limit} units"
            )?,
            JsonErrorKind::DeadlineExceeded { policy } => write!(
                formatter,
                "JSON operation exceeded policy {policy} deadline"
            )?,
            JsonErrorKind::TypeMismatch { expected, actual } => {
                write!(formatter, "expected JSON {expected:?}, got {actual:?}")?
            }
            JsonErrorKind::MissingField { name } => {
                write!(formatter, "missing JSON field {name:?}")?
            }
            JsonErrorKind::DuplicateField { name } => {
                write!(formatter, "duplicate JSON field {name:?}")?
            }
            JsonErrorKind::NumberOutOfRange => write!(formatter, "JSON number is out of range")?,
            JsonErrorKind::InvalidWriterState => write!(formatter, "invalid JSON writer state")?,
            JsonErrorKind::InvalidEdit => write!(formatter, "invalid JSON edit")?,
            JsonErrorKind::UnsupportedTransform => {
                write!(formatter, "unsupported JSON transformation")?
            }
        }
        if let Some(offset) = self.offset {
            write!(formatter, " at byte {offset}")?;
        }
        Ok(())
    }
}

impl std::error::Error for JsonError {}
