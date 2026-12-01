//! Pi RPC input and output frame codec.

use std::fmt::{Display, Formatter};
use std::io::BufRead;
use std::sync::Arc;

use pi_core::json::{JsonError, JsonKind, parse_raw_value};
use serde::de::{IgnoredAny, MapAccess, Visitor};
use serde::ser::SerializeMap;
use serde::{Deserializer, Serialize, Serializer};
use serde_json::value::RawValue;

#[derive(Clone, Debug)]
pub(crate) struct RpcFrame(Arc<RawValue>);

impl RpcFrame {
    pub(crate) fn as_bytes(&self) -> &[u8] {
        self.0.get().as_bytes()
    }

    pub(crate) fn document(&self) -> &Arc<RawValue> {
        &self.0
    }
}

#[derive(Clone, Debug)]
pub(crate) enum RpcRequestId {
    String(Arc<RawValue>),
    Number(Arc<RawValue>),
}

impl RpcRequestId {
    pub(crate) fn as_bytes(&self) -> &[u8] {
        match self {
            Self::String(value) | Self::Number(value) => value.get().as_bytes(),
        }
    }

    pub(crate) fn document(&self) -> &Arc<RawValue> {
        match self {
            Self::String(value) | Self::Number(value) => value,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) enum DecodedRpcCommand {
    Prompt {
        message: String,
        images: Option<Arc<RawValue>>,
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
    Raw(&'static str, &'a Arc<RawValue>),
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
    Serialization(String),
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
            Self::InvalidFrameRoot { actual } => write!(
                formatter,
                "RPC frame root must be an object, got {actual:?}"
            ),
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
            Self::Serialization(error) => formatter.write_str(error),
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
pub(crate) struct RawRpcCodec;

impl RawRpcCodec {
    pub(crate) const fn standard() -> Self {
        Self
    }

    pub(crate) fn parse_value(&self, bytes: Vec<u8>) -> Result<Arc<RawValue>, RawRpcError> {
        Ok(parse_raw_value(&bytes)?)
    }

    pub(crate) fn decode_line(&self, bytes: Vec<u8>) -> Result<DecodedRpcFrame, RawRpcError> {
        self.decode_raw(parse_raw_value(&bytes)?)
    }

    pub(crate) fn build_output_frame(
        &self,
        fields: &[RpcOutputField<'_>],
    ) -> Result<RpcFrame, RawRpcError> {
        let bytes = self.serialize_fields(fields, false)?;
        Ok(RpcFrame(parse_raw_value(&bytes)?))
    }

    pub(crate) fn publisher<'a, S: RawRpcSink>(self, sink: &'a mut S) -> RawRpcPublisher<'a, S> {
        RawRpcPublisher { codec: self, sink }
    }

    fn serialize_fields(
        &self,
        fields: &[RpcOutputField<'_>],
        line: bool,
    ) -> Result<Vec<u8>, RawRpcError> {
        let mut bytes = serde_json::to_vec(&OutputFields(fields))
            .map_err(|error| RawRpcError::Serialization(error.to_string()))?;
        if line {
            bytes.push(b'\n');
        }
        Ok(bytes)
    }

    fn decode_raw(&self, raw: Arc<RawValue>) -> Result<DecodedRpcFrame, RawRpcError> {
        if raw_kind(&raw) != JsonKind::Object {
            return Err(RawRpcError::InvalidFrameRoot {
                actual: raw_kind(&raw),
            });
        }
        let head = deserialize_head(&raw)
            .map_err(|error| RawRpcError::Serialization(error.to_string()))?;
        let command_type = head
            .frame_type
            .as_ref()
            .ok_or(RawRpcError::MissingType)
            .and_then(|value| decode_string(value).map_err(|_| RawRpcError::MissingType))?;
        let id = match head.id {
            None => None,
            Some(value) => match raw_kind(&value) {
                JsonKind::Null => None,
                JsonKind::String => Some(RpcRequestId::String(value)),
                JsonKind::Number => Some(RpcRequestId::Number(value)),
                _ => return Err(RawRpcError::InvalidId),
            },
        };
        let command = if command_type == "prompt" {
            let message = head
                .message
                .as_ref()
                .ok_or(RawRpcError::MissingCommandField {
                    command: "prompt",
                    field: "message",
                })
                .and_then(|value| {
                    decode_string(value).map_err(|_| RawRpcError::InvalidCommandField {
                        command: "prompt",
                        field: "message",
                    })
                })?;
            let streaming_behavior = head
                .streaming_behavior
                .as_ref()
                .map(|value| {
                    decode_string(value).map_err(|_| RawRpcError::InvalidCommandField {
                        command: "prompt",
                        field: "streamingBehavior",
                    })
                })
                .transpose()?;
            DecodedRpcCommand::Prompt {
                message,
                images: head.images,
                streaming_behavior,
            }
        } else {
            DecodedRpcCommand::Unknown
        };
        Ok(DecodedRpcFrame {
            frame: RpcFrame(raw),
            command_type,
            id,
            command,
        })
    }
}

#[derive(Default)]
struct RpcHead {
    frame_type: Option<Arc<RawValue>>,
    id: Option<Arc<RawValue>>,
    message: Option<Arc<RawValue>>,
    images: Option<Arc<RawValue>>,
    streaming_behavior: Option<Arc<RawValue>>,
}

fn deserialize_head(raw: &RawValue) -> Result<RpcHead, serde_json::Error> {
    struct HeadVisitor;
    impl<'de> Visitor<'de> for HeadVisitor {
        type Value = RpcHead;
        fn expecting(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("an RPC object")
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut head = RpcHead::default();
            while let Some(name) = map.next_key::<String>()? {
                match name.as_str() {
                    "type" => head.frame_type = Some(map.next_value()?),
                    "id" => head.id = Some(map.next_value()?),
                    "message" => head.message = Some(map.next_value()?),
                    "images" => head.images = Some(map.next_value()?),
                    "streamingBehavior" => head.streaming_behavior = Some(map.next_value()?),
                    _ => {
                        map.next_value::<IgnoredAny>()?;
                    }
                }
            }
            Ok(head)
        }
    }
    let mut deserializer = serde_json::Deserializer::from_str(raw.get());
    deserializer.disable_recursion_limit();
    let head = deserializer.deserialize_map(HeadVisitor)?;
    deserializer.end()?;
    Ok(head)
}

struct OutputFields<'a>(&'a [RpcOutputField<'a>]);
impl Serialize for OutputFields<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for field in self.0 {
            match field {
                RpcOutputField::String(name, value) => map.serialize_entry(name, value)?,
                RpcOutputField::Bool(name, value) => map.serialize_entry(name, value)?,
                RpcOutputField::Number(name, value) => {
                    let raw = RawValue::from_string((*value).to_owned())
                        .map_err(serde::ser::Error::custom)?;
                    map.serialize_entry(name, &raw)?;
                }
                RpcOutputField::Raw(name, value) => map.serialize_entry(name, value)?,
                RpcOutputField::Null(name) => map.serialize_entry(name, &Option::<()>::None)?,
            }
        }
        map.end()
    }
}

pub(crate) trait RawRpcSink {
    fn publish(&mut self, complete_frame: Vec<u8>);
}

pub(crate) struct RawRpcPublisher<'a, S: RawRpcSink> {
    codec: RawRpcCodec,
    sink: &'a mut S,
}

impl<S: RawRpcSink> RawRpcPublisher<'_, S> {
    pub(crate) fn publish_fields(
        &mut self,
        fields: &[RpcOutputField<'_>],
    ) -> Result<(), RawRpcError> {
        let complete = self.codec.serialize_fields(fields, true)?;
        self.sink.publish(complete);
        Ok(())
    }

    pub(crate) fn publish_bytes(&mut self, bytes: Vec<u8>) -> Result<(), RawRpcError> {
        let document = parse_raw_value(&bytes)?;
        if raw_kind(&document) != JsonKind::Object {
            return Err(RawRpcError::InvalidFrameRoot {
                actual: raw_kind(&document),
            });
        }
        let mut complete = document.get().as_bytes().to_vec();
        complete.push(b'\n');
        self.sink.publish(complete);
        Ok(())
    }
}

pub(crate) struct RawRpcReader {
    codec: RawRpcCodec,
}

impl RawRpcReader {
    pub(crate) const fn new(codec: RawRpcCodec) -> Self {
        Self { codec }
    }

    pub(crate) fn next<R: BufRead>(
        &mut self,
        reader: &mut R,
    ) -> Result<Option<DecodedRpcFrame>, RawRpcError> {
        let mut line = Vec::new();
        if reader
            .read_until(b'\n', &mut line)
            .map_err(|error| RawRpcError::Serialization(error.to_string()))?
            == 0
        {
            return Ok(None);
        }
        if line.last() == Some(&b'\n') {
            line.pop();
        }
        if line.last() == Some(&b'\r') {
            line.pop();
        }
        self.codec.decode_raw(parse_raw_value(&line)?).map(Some)
    }
}

fn decode_string(document: &RawValue) -> Result<String, serde_json::Error> {
    serde_json::from_str(document.get())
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
