//! Private Stage 2 Pi RPC frame codec.
//!
//! `rpc::handle_line`, `rpc::dispatch`, `RpcOutput`, and the UI bridge remain
//! deliberately unwired until the Task 11 compatibility atom.

use std::borrow::Cow;
use std::fmt::{Display, Formatter};
use std::io::BufRead;
use std::time::{Duration, Instant};

use pi_core::json::{
    JsonBudget, JsonDocument, JsonError, JsonKind, JsonPolicy, JsonWriter, read_json_line,
};

pub(crate) const MIB: u64 = 1024 * 1024;

static RPC_INPUT_LINE: JsonPolicy = JsonPolicy::new(
    "rpc.raw.physical-input-line",
    64 * MIB,
    64 * MIB,
    Duration::from_secs(30),
);
static RPC_VALUE: JsonPolicy =
    JsonPolicy::new("rpc.raw.value", 512 * MIB, 0, Duration::from_secs(30));
static RPC_OUTPUT: JsonPolicy = JsonPolicy::new(
    "rpc.raw.complete-output-frame",
    0,
    512 * MIB,
    Duration::from_secs(30),
);

#[derive(Clone, Copy)]
pub(crate) struct RawRpcPolicies {
    physical_line: &'static JsonPolicy,
    value: &'static JsonPolicy,
    output: &'static JsonPolicy,
}

impl RawRpcPolicies {
    pub(crate) const fn injected(
        physical_line: &'static JsonPolicy,
        value: &'static JsonPolicy,
        output: &'static JsonPolicy,
    ) -> Self {
        Self {
            physical_line,
            value,
            output,
        }
    }

    const fn standard() -> Self {
        Self::injected(&RPC_INPUT_LINE, &RPC_VALUE, &RPC_OUTPUT)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RawRpcLimits {
    pub(crate) physical_input_line_bytes: u64,
    pub(crate) output_frame_bytes: u64,
}

/// One validated Pi RPC command/event envelope.
#[derive(Clone, Debug)]
pub(crate) struct RpcFrame(JsonDocument);

impl RpcFrame {
    pub(crate) fn as_bytes(&self) -> &[u8] {
        self.0.as_document_bytes()
    }

    pub(crate) fn document(&self) -> &JsonDocument {
        &self.0
    }
}

#[derive(Clone, Debug)]
pub(crate) enum RpcRequestId {
    String(JsonDocument),
    Number(JsonDocument),
}

impl RpcRequestId {
    pub(crate) fn as_bytes(&self) -> &[u8] {
        match self {
            Self::String(value) | Self::Number(value) => value.as_value_bytes(),
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) enum DecodedRpcCommand {
    Prompt {
        message: String,
        images: Option<JsonDocument>,
        streaming_behavior: Option<String>,
    },
    Unknown,
}

#[derive(Clone, Debug)]
pub(crate) struct DecodedRpcFrame {
    frame: RpcFrame,
    command_type: String,
    id: Option<RpcRequestId>,
    command: DecodedRpcCommand,
}

impl DecodedRpcFrame {
    pub(crate) fn frame(&self) -> &RpcFrame {
        &self.frame
    }

    pub(crate) fn command_type(&self) -> &str {
        &self.command_type
    }

    pub(crate) fn id(&self) -> Option<&RpcRequestId> {
        self.id.as_ref()
    }

    pub(crate) fn command(&self) -> &DecodedRpcCommand {
        &self.command
    }
}

#[derive(Clone, Copy)]
pub(crate) enum RpcOutputField<'a> {
    String(&'static str, &'a str),
    Bool(&'static str, bool),
    Number(&'static str, &'a str),
    Raw(&'static str, &'a JsonDocument),
    Null(&'static str),
}

#[derive(Debug)]
pub(crate) enum RawRpcError {
    Json(JsonError),
    InvalidFrameRoot {
        actual: JsonKind,
    },
    MissingType,
    InvalidId,
    MissingCommandField {
        command: &'static str,
        field: &'static str,
    },
    InvalidCommandField {
        command: &'static str,
        field: &'static str,
    },
    SizeOverflow {
        operation: &'static str,
    },
    FrameLimit {
        operation: &'static str,
        actual: u64,
        limit: u64,
    },
    DeadlineExceeded {
        operation: &'static str,
    },
}

impl From<JsonError> for RawRpcError {
    fn from(error: JsonError) -> Self {
        Self::Json(error)
    }
}

impl Display for RawRpcError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Json(error) => Display::fmt(error, formatter),
            Self::InvalidFrameRoot { actual } => {
                write!(
                    formatter,
                    "RPC frame root must be an object, got {actual:?}"
                )
            }
            Self::MissingType => formatter.write_str("RPC frame is missing string type"),
            Self::InvalidId => {
                formatter.write_str("RPC id must be a string, number, null, or absent")
            }
            Self::MissingCommandField { command, field } => {
                write!(formatter, "RPC {command} command is missing {field}")
            }
            Self::InvalidCommandField { command, field } => {
                write!(formatter, "RPC {command}.{field} has invalid type")
            }
            Self::SizeOverflow { operation } => write!(formatter, "{operation} size overflow"),
            Self::FrameLimit {
                operation,
                actual,
                limit,
            } => write!(
                formatter,
                "{operation} is {actual} bytes; frame limit is {limit}"
            ),
            Self::DeadlineExceeded { operation } => {
                write!(formatter, "{operation} exceeded its inherited deadline")
            }
        }
    }
}

impl std::error::Error for RawRpcError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Json(error) => Some(error),
            _ => None,
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct RawRpcCodec {
    policies: RawRpcPolicies,
    inherited_deadline: Option<Instant>,
}

impl RawRpcCodec {
    pub(crate) const fn standard() -> Self {
        Self {
            policies: RawRpcPolicies::standard(),
            inherited_deadline: None,
        }
    }

    pub(crate) const fn with_policies(policies: RawRpcPolicies) -> Self {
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

    pub(crate) const fn limits(&self) -> RawRpcLimits {
        RawRpcLimits {
            physical_input_line_bytes: self.policies.physical_line.max_input_bytes,
            output_frame_bytes: self.policies.output.max_output_bytes,
        }
    }

    pub(crate) fn parse_value(&self, bytes: Vec<u8>) -> Result<JsonDocument, RawRpcError> {
        parse(bytes, self.policies.value, self.inherited_deadline)
    }

    pub(crate) fn decode_line(&self, bytes: Vec<u8>) -> Result<DecodedRpcFrame, RawRpcError> {
        let document = parse(bytes, self.policies.physical_line, self.inherited_deadline)?;
        self.decode_document(document, self.policies.physical_line)
    }

    pub(crate) fn build_output_frame(
        &self,
        fields: &[RpcOutputField<'_>],
    ) -> Result<RpcFrame, RawRpcError> {
        self.checked_frame_bytes("rpc output", fields.iter().flat_map(field_minimum_lengths))?;
        let budget = JsonBudget::start(self.policies.output, self.inherited_deadline)?;
        let mut writer = JsonWriter::new(budget);
        writer.begin_object()?;
        for field in fields {
            match field {
                RpcOutputField::String(name, value) => {
                    writer.member_name(name)?;
                    writer.string(value)?;
                }
                RpcOutputField::Bool(name, value) => {
                    writer.member_name(name)?;
                    writer.bool(*value)?;
                }
                RpcOutputField::Number(name, value) => {
                    writer.member_name(name)?;
                    writer.number_lexeme(value)?;
                }
                RpcOutputField::Raw(name, value) => {
                    writer.member_name(name)?;
                    writer.raw_value(value.root())?;
                }
                RpcOutputField::Null(name) => {
                    writer.member_name(name)?;
                    writer.null()?;
                }
            }
        }
        writer.end_object()?;
        let decoded = self.decode_document(writer.finish()?, self.policies.output)?;
        Ok(decoded.frame)
    }

    /// Completes the whole physical frame before returning bytes to an ordered
    /// writer. A failure drops private partial bytes and exposes no queue item.
    pub(crate) fn complete_output(&self, frame: RpcFrame) -> Result<Vec<u8>, RawRpcError> {
        let document_length =
            u64::try_from(frame.as_bytes().len()).map_err(|_| RawRpcError::SizeOverflow {
                operation: "rpc output",
            })?;
        let complete_length = self.checked_frame_bytes("rpc output", [document_length, 1])?;
        let capacity = usize::try_from(complete_length).map_err(|_| RawRpcError::SizeOverflow {
            operation: "rpc output",
        })?;
        let deadline = operation_deadline(self.policies.output, self.inherited_deadline)?;
        let mut complete = Vec::with_capacity(capacity);
        for chunk in frame.as_bytes().chunks(4 * 1024) {
            if Instant::now() >= deadline {
                return Err(RawRpcError::DeadlineExceeded {
                    operation: "rpc output",
                });
            }
            complete.extend_from_slice(chunk);
        }
        if Instant::now() >= deadline {
            return Err(RawRpcError::DeadlineExceeded {
                operation: "rpc output",
            });
        }
        complete.push(b'\n');
        Ok(complete)
    }

    pub(crate) fn checked_frame_bytes(
        &self,
        operation: &'static str,
        parts: impl IntoIterator<Item = u64>,
    ) -> Result<u64, RawRpcError> {
        let mut total = 0_u64;
        for part in parts {
            total = total
                .checked_add(part)
                .ok_or(RawRpcError::SizeOverflow { operation })?;
        }
        let limit = self.policies.output.max_output_bytes;
        if total > limit {
            return Err(RawRpcError::FrameLimit {
                operation,
                actual: total,
                limit,
            });
        }
        Ok(total)
    }

    fn decode_document(
        &self,
        document: JsonDocument,
        policy: &'static JsonPolicy,
    ) -> Result<DecodedRpcFrame, RawRpcError> {
        if document.root_kind() != JsonKind::Object {
            return Err(RawRpcError::InvalidFrameRoot {
                actual: document.root_kind(),
            });
        }

        let mut scan_budget = JsonBudget::start(policy, self.inherited_deadline)?;
        let mut cursor = document.object(&mut scan_budget)?;
        let mut members = Vec::new();
        while let Some(member) = cursor.next_member()? {
            members.push(member);
        }
        drop(cursor);
        let mut decode_budget = JsonBudget::start(policy, self.inherited_deadline)?;

        let mut frame_type = None;
        let mut id = None;
        let mut message = None;
        let mut images = None;
        let mut streaming_behavior = None;
        for member in members {
            let name = member.name().copy_decoded(&mut decode_budget)?;
            match name.as_str() {
                "type" => frame_type = Some(member.value().share()),
                "id" => id = Some(member.value().share()),
                "message" => message = Some(member.value().share()),
                "images" => images = Some(member.value().share()),
                "streamingBehavior" => streaming_behavior = Some(member.value().share()),
                _ => {}
            }
        }

        let command_type = frame_type
            .as_ref()
            .ok_or(RawRpcError::MissingType)
            .and_then(|value| {
                decode_string(value, &mut decode_budget).map_err(|_| RawRpcError::MissingType)
            })?;
        let id = match id {
            None => None,
            Some(value) => match value.root_kind() {
                JsonKind::Null => None,
                JsonKind::String => Some(RpcRequestId::String(value)),
                JsonKind::Number => Some(RpcRequestId::Number(value)),
                _ => return Err(RawRpcError::InvalidId),
            },
        };
        let command = if command_type == "prompt" {
            let message = message
                .as_ref()
                .ok_or(RawRpcError::MissingCommandField {
                    command: "prompt",
                    field: "message",
                })
                .and_then(|value| {
                    decode_string(value, &mut decode_budget).map_err(|_| {
                        RawRpcError::InvalidCommandField {
                            command: "prompt",
                            field: "message",
                        }
                    })
                })?;
            let streaming_behavior = streaming_behavior
                .as_ref()
                .map(|value| {
                    decode_string(value, &mut decode_budget).map_err(|_| {
                        RawRpcError::InvalidCommandField {
                            command: "prompt",
                            field: "streamingBehavior",
                        }
                    })
                })
                .transpose()?;
            DecodedRpcCommand::Prompt {
                message,
                images,
                streaming_behavior,
            }
        } else {
            DecodedRpcCommand::Unknown
        };

        Ok(DecodedRpcFrame {
            frame: RpcFrame(document),
            command_type,
            id,
            command,
        })
    }
}

pub(crate) struct RawRpcReader {
    codec: RawRpcCodec,
    source_offset: u64,
}

impl RawRpcReader {
    pub(crate) const fn new(codec: RawRpcCodec) -> Self {
        Self {
            codec,
            source_offset: 0,
        }
    }

    pub(crate) fn next<R: BufRead>(
        &mut self,
        reader: &mut R,
    ) -> Result<Option<DecodedRpcFrame>, RawRpcError> {
        let mut budget = JsonBudget::start(
            self.codec.policies.physical_line,
            self.codec.inherited_deadline,
        )?;
        let Some(mut line) = read_json_line(reader, self.source_offset, &mut budget)? else {
            return Ok(None);
        };
        self.source_offset = line.source_range.end;
        if line.bytes.last() == Some(&b'\r') {
            line.bytes.pop();
        }
        self.codec.decode_line(line.bytes).map(Some)
    }
}

fn parse(
    bytes: Vec<u8>,
    policy: &'static JsonPolicy,
    inherited_deadline: Option<Instant>,
) -> Result<JsonDocument, RawRpcError> {
    let mut budget = JsonBudget::start(policy, inherited_deadline)?;
    Ok(JsonDocument::parse_owned(bytes, &mut budget)?)
}

fn decode_string(document: &JsonDocument, budget: &mut JsonBudget) -> Result<String, JsonError> {
    let root = document.root();
    let value: Cow<'_, str> = root.as_str(budget)?;
    Ok(value.into_owned())
}

fn value_len(document: &JsonDocument) -> u64 {
    u64::try_from(document.as_value_bytes().len())
        .expect("JSON document length must fit u64 on supported targets")
}

fn field_minimum_lengths(field: &RpcOutputField<'_>) -> [u64; 2] {
    let (name, value_length) = match field {
        RpcOutputField::String(name, value) | RpcOutputField::Number(name, value) => (
            *name,
            u64::try_from(value.len()).expect("RPC string length fits u64"),
        ),
        RpcOutputField::Bool(name, _) => (*name, 5),
        RpcOutputField::Raw(name, value) => (*name, value_len(value)),
        RpcOutputField::Null(name) => (*name, 4),
    };
    [
        u64::try_from(name.len()).expect("RPC field name length fits u64"),
        value_length,
    ]
}

fn operation_deadline(
    policy: &'static JsonPolicy,
    inherited_deadline: Option<Instant>,
) -> Result<Instant, RawRpcError> {
    let now = Instant::now();
    let policy_deadline =
        now.checked_add(policy.max_elapsed)
            .ok_or(RawRpcError::DeadlineExceeded {
                operation: "rpc output",
            })?;
    let deadline = inherited_deadline.map_or(policy_deadline, |value| value.min(policy_deadline));
    if now >= deadline {
        return Err(RawRpcError::DeadlineExceeded {
            operation: "rpc output",
        });
    }
    Ok(deadline)
}
