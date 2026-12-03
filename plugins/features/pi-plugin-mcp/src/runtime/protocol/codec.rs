use std::fmt::Formatter;
use std::sync::Arc;

use pi_core::json::{JsonError, JsonKind, parse_raw_value};
use serde::Deserializer;
use serde::de::{MapAccess, SeqAccess, Visitor};
use serde_json::value::RawValue;

use super::model::{McpEnvelope, McpErrorData, McpIncoming, McpRequestId};

#[derive(Clone, Debug, thiserror::Error)]
pub(crate) enum McpProtocolError {
    #[error(transparent)]
    Json(#[from] JsonError),
    #[error("MCP JSON-RPC envelope must be an object or array, got {actual:?}")]
    InvalidEnvelopeRoot { actual: JsonKind },
    #[error("MCP JSON-RPC batch must contain at least one message")]
    EmptyBatch,
    #[error("nested MCP JSON-RPC batches are not supported")]
    NestedBatch,
    #[error("MCP JSON-RPC envelope is missing {field}")]
    MissingField { field: &'static str },
    #[error("MCP JSON-RPC envelope contains duplicate {field}")]
    DuplicateField { field: &'static str },
    #[error("MCP JSON-RPC {field} has an invalid type or value")]
    InvalidField { field: &'static str },
    #[error("MCP JSON-RPC version must be exactly \"2.0\"")]
    InvalidVersion,
    #[error("MCP JSON-RPC envelope has conflicting or incomplete routing fields")]
    InvalidMessageShape,
}

#[derive(Clone, Copy)]
pub(crate) struct McpProtocolCodec;
impl McpProtocolCodec {
    pub(crate) const fn standard() -> Self {
        Self
    }

    pub(crate) fn decode(&self, bytes: Vec<u8>) -> Result<McpIncoming, McpProtocolError> {
        self.decode_raw(parse_raw_value(&bytes)?, true)
    }

    pub(crate) fn decode_request_id(
        &self,
        document: &Arc<RawValue>,
    ) -> Result<McpRequestId, McpProtocolError> {
        decode_id(document)
    }

    pub(crate) fn numeric_request_id(&self, value: i64) -> Result<McpRequestId, McpProtocolError> {
        let raw = parse_raw_value(value.to_string().as_bytes())?;
        Ok(McpRequestId::Number { value, raw })
    }

    fn decode_raw(
        &self,
        document: Arc<RawValue>,
        allow_batch: bool,
    ) -> Result<McpIncoming, McpProtocolError> {
        match raw_kind(&document) {
            JsonKind::Object => self.decode_object(document),
            JsonKind::Array if allow_batch => self.decode_batch(document),
            JsonKind::Array => Err(McpProtocolError::NestedBatch),
            actual => Err(McpProtocolError::InvalidEnvelopeRoot { actual }),
        }
    }

    fn decode_batch(&self, document: Arc<RawValue>) -> Result<McpIncoming, McpProtocolError> {
        let entries = raw_array(&document).map_err(|_| McpProtocolError::InvalidEnvelopeRoot {
            actual: JsonKind::Array,
        })?;
        if entries.is_empty() {
            return Err(McpProtocolError::EmptyBatch);
        }
        let mut messages = Vec::with_capacity(entries.len());
        let mut terminal_error = None;
        for entry in entries {
            match self.decode_raw(entry, false) {
                Ok(message) => messages.push(message),
                Err(error @ McpProtocolError::Json(_)) => return Err(error),
                Err(error) => {
                    terminal_error = Some(error);
                    break;
                }
            }
        }
        Ok(McpIncoming::Batch {
            envelope: McpEnvelope::new(document),
            messages,
            terminal_error,
        })
    }

    fn decode_object(&self, document: Arc<RawValue>) -> Result<McpIncoming, McpProtocolError> {
        let mut heads = EnvelopeHeads::default();
        for (name, value) in
            raw_members(&document).map_err(|_| McpProtocolError::InvalidMessageShape)?
        {
            match name.as_str() {
                "jsonrpc" => set_once(&mut heads.jsonrpc, value, "jsonrpc")?,
                "id" => {
                    heads.id_seen = true;
                    set_once(&mut heads.id, value, "id")?;
                }
                "method" => set_once(&mut heads.method, value, "method")?,
                "params" => set_once(&mut heads.params, value, "params")?,
                "result" => set_once(&mut heads.result, value, "result")?,
                "error" => set_once(&mut heads.error, value, "error")?,
                _ => {}
            }
        }
        let version = heads
            .jsonrpc
            .as_ref()
            .ok_or(McpProtocolError::MissingField { field: "jsonrpc" })?;
        if decode_string(version, "jsonrpc")? != "2.0" {
            return Err(McpProtocolError::InvalidVersion);
        }
        let envelope = McpEnvelope::new(document);
        if let Some(method) = heads.method {
            if heads.result.is_some() || heads.error.is_some() {
                return Err(McpProtocolError::InvalidMessageShape);
            }
            let method = decode_string(&method, "method")?;
            if heads.id_seen {
                let id = heads
                    .id
                    .as_ref()
                    .ok_or(McpProtocolError::InvalidField { field: "id" })
                    .and_then(decode_id)?;
                Ok(McpIncoming::Request {
                    envelope,
                    id,
                    method,
                    params: heads.params,
                })
            } else {
                Ok(McpIncoming::Notification {
                    envelope,
                    method,
                    params: heads.params,
                })
            }
        } else if let Some(result) = heads.result {
            if heads.error.is_some() || heads.params.is_some() || !heads.id_seen {
                return Err(McpProtocolError::InvalidMessageShape);
            }
            let id = heads
                .id
                .as_ref()
                .ok_or(McpProtocolError::InvalidField { field: "id" })
                .and_then(decode_id)?;
            Ok(McpIncoming::Response {
                envelope,
                id,
                result,
            })
        } else if let Some(error) = heads.error {
            if heads.params.is_some() || heads.result.is_some() {
                return Err(McpProtocolError::InvalidMessageShape);
            }
            let id = match heads.id.as_ref() {
                None => None,
                Some(value) if raw_kind(value) == JsonKind::Null => None,
                Some(value) => Some(decode_id(value)?),
            };
            Ok(McpIncoming::Error {
                envelope,
                id,
                error: decode_error(error)?,
            })
        } else {
            Err(McpProtocolError::InvalidMessageShape)
        }
    }
}

#[derive(Default)]
struct EnvelopeHeads {
    jsonrpc: Option<Arc<RawValue>>,
    id_seen: bool,
    id: Option<Arc<RawValue>>,
    method: Option<Arc<RawValue>>,
    params: Option<Arc<RawValue>>,
    result: Option<Arc<RawValue>>,
    error: Option<Arc<RawValue>>,
}
fn set_once(
    slot: &mut Option<Arc<RawValue>>,
    value: Arc<RawValue>,
    field: &'static str,
) -> Result<(), McpProtocolError> {
    if slot.replace(value).is_some() {
        return Err(McpProtocolError::DuplicateField { field });
    }
    Ok(())
}

fn decode_id(document: &Arc<RawValue>) -> Result<McpRequestId, McpProtocolError> {
    match raw_kind(document) {
        JsonKind::String => {
            let value = decode_string(document, "id")?;
            let numeric_value = decode_i64_string(&value);
            Ok(McpRequestId::String {
                value,
                numeric_value,
                raw: document.clone(),
            })
        }
        JsonKind::Number => Ok(McpRequestId::Number {
            value: decode_i64(document, "id")?,
            raw: document.clone(),
        }),
        _ => Err(McpProtocolError::InvalidField { field: "id" }),
    }
}

fn decode_error(document: Arc<RawValue>) -> Result<McpErrorData, McpProtocolError> {
    if raw_kind(&document) != JsonKind::Object {
        return Err(McpProtocolError::InvalidField { field: "error" });
    }
    let mut code = None;
    let mut message = None;
    let mut data = None;
    for (name, value) in
        raw_members(&document).map_err(|_| McpProtocolError::InvalidField { field: "error" })?
    {
        match name.as_str() {
            "code" => set_once(&mut code, value, "error.code")?,
            "message" => set_once(&mut message, value, "error.message")?,
            "data" => set_once(&mut data, value, "error.data")?,
            _ => {}
        }
    }
    let code = code
        .as_ref()
        .ok_or(McpProtocolError::MissingField {
            field: "error.code",
        })
        .and_then(|value| decode_i64(value, "error.code"))
        .and_then(|value| {
            i32::try_from(value).map_err(|_| McpProtocolError::InvalidField {
                field: "error.code",
            })
        })?;
    let message = message
        .as_ref()
        .ok_or(McpProtocolError::MissingField {
            field: "error.message",
        })
        .and_then(|value| decode_string(value, "error.message"))?;
    Ok(McpErrorData::new(document, code, message, data))
}

fn decode_i64(document: &RawValue, field: &'static str) -> Result<i64, McpProtocolError> {
    document
        .get()
        .parse()
        .map_err(|_| McpProtocolError::InvalidField { field })
}
pub(super) fn decode_i64_string(value: &str) -> Option<i64> {
    value.parse().ok()
}
fn decode_string(document: &RawValue, field: &'static str) -> Result<String, McpProtocolError> {
    serde_json::from_str(document.get()).map_err(|_| McpProtocolError::InvalidField { field })
}

fn raw_kind(document: &RawValue) -> JsonKind {
    match document.get().as_bytes().first().copied() {
        Some(b'{') => JsonKind::Object,
        Some(b'[') => JsonKind::Array,
        Some(b'"') => JsonKind::String,
        Some(b't' | b'f') => JsonKind::Bool,
        Some(b'n') => JsonKind::Null,
        _ => JsonKind::Number,
    }
}

struct MembersVisitor;
impl<'de> Visitor<'de> for MembersVisitor {
    type Value = Vec<(String, Arc<RawValue>)>;
    fn expecting(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a JSON object")
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut members = Vec::new();
        while let Some(entry) = map.next_entry()? {
            members.push(entry);
        }
        Ok(members)
    }
}
fn raw_members(document: &RawValue) -> Result<Vec<(String, Arc<RawValue>)>, serde_json::Error> {
    let mut deserializer = serde_json::Deserializer::from_str(document.get());
    deserializer.disable_recursion_limit();
    let value = deserializer.deserialize_map(MembersVisitor)?;
    deserializer.end()?;
    Ok(value)
}
struct ArrayVisitor;
impl<'de> Visitor<'de> for ArrayVisitor {
    type Value = Vec<Arc<RawValue>>;
    fn expecting(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a JSON array")
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let mut values = Vec::new();
        while let Some(value) = seq.next_element()? {
            values.push(value);
        }
        Ok(values)
    }
}
fn raw_array(document: &RawValue) -> Result<Vec<Arc<RawValue>>, serde_json::Error> {
    let mut deserializer = serde_json::Deserializer::from_str(document.get());
    deserializer.disable_recursion_limit();
    let value = deserializer.deserialize_seq(ArrayVisitor)?;
    deserializer.end()?;
    Ok(value)
}
