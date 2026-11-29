use std::time::{Duration, Instant};

use pi_core::json::{JsonBudget, JsonDocument, JsonError, JsonKind, JsonPolicy, JsonWriter};

use super::model::{McpEnvelope, McpErrorData, McpIncoming, McpRequestId};

const MIB: u64 = 1024 * 1024;
const DEADLINE_CHECK_INTERVAL: usize = 4 * 1024;

static MCP_PROTOCOL: JsonPolicy = JsonPolicy::new(
    "mcp.protocol.message",
    16 * MIB,
    16 * MIB,
    Duration::from_secs(30),
);

#[derive(Clone, Copy)]
pub(crate) struct McpProtocolPolicies {
    message: &'static JsonPolicy,
}

impl McpProtocolPolicies {
    pub(crate) const fn injected(message: &'static JsonPolicy) -> Self {
        Self { message }
    }

    const fn standard() -> Self {
        Self::injected(&MCP_PROTOCOL)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct McpProtocolLimits {
    pub(crate) message_bytes: u64,
    pub(crate) elapsed: Duration,
}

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
pub(crate) struct McpProtocolCodec {
    policies: McpProtocolPolicies,
    inherited_deadline: Option<Instant>,
}

impl McpProtocolCodec {
    pub(crate) const fn standard() -> Self {
        Self {
            policies: McpProtocolPolicies::standard(),
            inherited_deadline: None,
        }
    }

    pub(crate) const fn with_policies(policies: McpProtocolPolicies) -> Self {
        Self {
            policies,
            inherited_deadline: None,
        }
    }

    pub(crate) const fn with_inherited_deadline(
        mut self,
        inherited_deadline: Option<Instant>,
    ) -> Self {
        self.inherited_deadline = inherited_deadline;
        self
    }

    pub(crate) const fn limits(&self) -> McpProtocolLimits {
        McpProtocolLimits {
            message_bytes: self.policies.message.max_input_bytes,
            elapsed: self.policies.message.max_elapsed,
        }
    }

    pub(crate) fn decode(&self, bytes: Vec<u8>) -> Result<McpIncoming, McpProtocolError> {
        let mut budget = JsonBudget::start(self.policies.message, self.inherited_deadline)?;
        let document = JsonDocument::parse_owned(bytes, &mut budget)?;
        let incoming = self.decode_document(document, &mut budget, true)?;
        budget.checkpoint()?;
        Ok(incoming)
    }

    /// Decodes one already validated request-ID value under the protocol policy.
    pub(crate) fn decode_request_id(
        &self,
        document: &JsonDocument,
    ) -> Result<McpRequestId, McpProtocolError> {
        let mut budget = JsonBudget::start(self.policies.message, self.inherited_deadline)?;
        let id = decode_id(document, &mut budget)?;
        budget.checkpoint()?;
        Ok(id)
    }

    /// Creates one canonical numeric request ID without a recursive JSON bridge.
    pub(crate) fn numeric_request_id(&self, value: i64) -> Result<McpRequestId, McpProtocolError> {
        let budget = JsonBudget::start(self.policies.message, self.inherited_deadline)?;
        let mut writer = JsonWriter::new(budget);
        writer.number_lexeme(&value.to_string())?;
        let (document, budget) = writer.finish_with_budget()?;
        budget.checkpoint()?;
        Ok(McpRequestId::Number {
            value,
            raw: document,
        })
    }

    fn decode_document(
        &self,
        document: JsonDocument,
        budget: &mut JsonBudget,
        allow_batch: bool,
    ) -> Result<McpIncoming, McpProtocolError> {
        match document.root_kind() {
            JsonKind::Object => self.decode_object(document, budget),
            JsonKind::Array if allow_batch => self.decode_batch(document, budget),
            JsonKind::Array => Err(McpProtocolError::NestedBatch),
            actual => Err(McpProtocolError::InvalidEnvelopeRoot { actual }),
        }
    }

    fn decode_batch(
        &self,
        document: JsonDocument,
        budget: &mut JsonBudget,
    ) -> Result<McpIncoming, McpProtocolError> {
        let mut cursor = document.array(budget)?;
        let mut entries = Vec::new();
        while let Some(entry) = cursor.next_element()? {
            entries.push(entry.share());
        }
        drop(cursor);
        if entries.is_empty() {
            return Err(McpProtocolError::EmptyBatch);
        }

        let mut messages = Vec::with_capacity(entries.len());
        let mut terminal_error = None;
        for entry in entries {
            match self.decode_document(entry, budget, false) {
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

    fn decode_object(
        &self,
        document: JsonDocument,
        budget: &mut JsonBudget,
    ) -> Result<McpIncoming, McpProtocolError> {
        let mut heads = EnvelopeHeads::default();
        let mut cursor = document.object(budget)?;
        while let Some((name, value)) = cursor.next_decoded_member()? {
            match name.as_str() {
                "jsonrpc" => set_once(&mut heads.jsonrpc, value.share(), "jsonrpc")?,
                "id" => {
                    heads.id_seen = true;
                    set_once(&mut heads.id, value.share(), "id")?;
                }
                "method" => set_once(&mut heads.method, value.share(), "method")?,
                "params" => set_once(&mut heads.params, value.share(), "params")?,
                "result" => set_once(&mut heads.result, value.share(), "result")?,
                "error" => set_once(&mut heads.error, value.share(), "error")?,
                _ => {}
            }
        }
        drop(cursor);

        let version = heads
            .jsonrpc
            .as_ref()
            .ok_or(McpProtocolError::MissingField { field: "jsonrpc" })?;
        if decode_string(version, budget, "jsonrpc")? != "2.0" {
            return Err(McpProtocolError::InvalidVersion);
        }

        let envelope = McpEnvelope::new(document);
        if let Some(method) = heads.method {
            if heads.result.is_some() || heads.error.is_some() {
                return Err(McpProtocolError::InvalidMessageShape);
            }
            let method = decode_string(&method, budget, "method")?;
            if heads.id_seen {
                let id = heads
                    .id
                    .as_ref()
                    .ok_or(McpProtocolError::InvalidField { field: "id" })
                    .and_then(|value| decode_id(value, budget))?;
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
                .and_then(|value| decode_id(value, budget))?;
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
                Some(value) if value.root_kind() == JsonKind::Null => None,
                Some(value) => Some(decode_id(value, budget)?),
            };
            Ok(McpIncoming::Error {
                envelope,
                id,
                error: decode_error(error, budget)?,
            })
        } else {
            Err(McpProtocolError::InvalidMessageShape)
        }
    }
}

#[derive(Default)]
struct EnvelopeHeads {
    jsonrpc: Option<JsonDocument>,
    id_seen: bool,
    id: Option<JsonDocument>,
    method: Option<JsonDocument>,
    params: Option<JsonDocument>,
    result: Option<JsonDocument>,
    error: Option<JsonDocument>,
}

fn set_once(
    slot: &mut Option<JsonDocument>,
    value: JsonDocument,
    field: &'static str,
) -> Result<(), McpProtocolError> {
    if slot.replace(value).is_some() {
        return Err(McpProtocolError::DuplicateField { field });
    }
    Ok(())
}

fn decode_id(
    document: &JsonDocument,
    budget: &mut JsonBudget,
) -> Result<McpRequestId, McpProtocolError> {
    match document.root_kind() {
        JsonKind::String => {
            let value = decode_string(document, budget, "id")?;
            let numeric_value = decode_i64_string(&value, budget)?;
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

fn decode_error(
    document: JsonDocument,
    budget: &mut JsonBudget,
) -> Result<McpErrorData, McpProtocolError> {
    if document.root_kind() != JsonKind::Object {
        return Err(McpProtocolError::InvalidField { field: "error" });
    }
    let mut code = None;
    let mut message = None;
    let mut data = None;
    let mut cursor = document.object(budget)?;
    while let Some((name, value)) = cursor.next_decoded_member()? {
        match name.as_str() {
            "code" => set_once(&mut code, value.share(), "error.code")?,
            "message" => set_once(&mut message, value.share(), "error.message")?,
            "data" => set_once(&mut data, value.share(), "error.data")?,
            _ => {}
        }
    }
    drop(cursor);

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
        .and_then(|value| decode_string(value, budget, "error.message"))?;
    Ok(McpErrorData::new(document, code, message, data))
}

fn decode_i64(document: &JsonDocument, field: &'static str) -> Result<i64, McpProtocolError> {
    if document.root_kind() != JsonKind::Number {
        return Err(McpProtocolError::InvalidField { field });
    }
    let bytes = document.root().as_bytes();
    // A signed i64 JSON integer is at most twenty bytes including its sign. Rejecting
    // longer lexemes before inspection keeps this typed routing-head decode constant-bounded.
    if bytes.len() > 20 {
        return Err(McpProtocolError::InvalidField { field });
    }
    let (negative, digits) = match bytes {
        [b'-', digits @ ..] => (true, digits),
        digits => (false, digits),
    };
    if digits.is_empty() {
        return Err(McpProtocolError::InvalidField { field });
    }
    let mut magnitude = 0_u64;
    for &digit in digits {
        if !digit.is_ascii_digit() {
            return Err(McpProtocolError::InvalidField { field });
        }
        magnitude = magnitude
            .checked_mul(10)
            .and_then(|value| value.checked_add(u64::from(digit - b'0')))
            .ok_or(McpProtocolError::InvalidField { field })?;
    }
    if negative {
        if magnitude == (i64::MAX as u64) + 1 {
            Ok(i64::MIN)
        } else {
            i64::try_from(magnitude)
                .ok()
                .and_then(i64::checked_neg)
                .ok_or(McpProtocolError::InvalidField { field })
        }
    } else {
        i64::try_from(magnitude).map_err(|_| McpProtocolError::InvalidField { field })
    }
}

pub(super) fn decode_i64_string(
    value: &str,
    budget: &mut JsonBudget,
) -> Result<Option<i64>, McpProtocolError> {
    let bytes = value.as_bytes();
    let mut negative = false;
    let mut digit_count = 0_usize;
    let mut magnitude = 0_u64;
    let mut position = 0_usize;

    budget.checkpoint()?;
    for chunk in bytes.chunks(DEADLINE_CHECK_INTERVAL) {
        budget
            .charge_work(u64::try_from(chunk.len()).expect("MCP ID chunk length must fit u64"))?;
        budget.checkpoint()?;
        for &byte in chunk {
            if position == 0 && matches!(byte, b'+' | b'-') {
                negative = byte == b'-';
                position += 1;
                continue;
            }
            if !byte.is_ascii_digit() {
                return Ok(None);
            }
            digit_count += 1;
            magnitude = match magnitude
                .checked_mul(10)
                .and_then(|current| current.checked_add(u64::from(byte - b'0')))
            {
                Some(value) => value,
                None => return Ok(None),
            };
            position += 1;
        }
    }
    budget.checkpoint()?;
    if digit_count == 0 {
        return Ok(None);
    }
    if negative {
        if magnitude == (i64::MAX as u64) + 1 {
            Ok(Some(i64::MIN))
        } else {
            Ok(i64::try_from(magnitude).ok().and_then(i64::checked_neg))
        }
    } else {
        Ok(i64::try_from(magnitude).ok())
    }
}

fn decode_string(
    document: &JsonDocument,
    budget: &mut JsonBudget,
    field: &'static str,
) -> Result<String, McpProtocolError> {
    if document.root_kind() != JsonKind::String {
        return Err(McpProtocolError::InvalidField { field });
    }
    Ok(document.root().as_str(budget)?.into_owned())
}
