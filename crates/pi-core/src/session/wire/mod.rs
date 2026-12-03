//! Stable, implementation-independent values shared by Pi session storage and
//! session lifecycle plugins.

use std::collections::HashSet;
use std::fmt;
use std::ops::Range;
use std::sync::{Arc, OnceLock};

use serde::de::DeserializeOwned;
use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::value::RawValue;

use crate::json::parse_raw_value;
use crate::{CustomMessage, CustomMessageContent, Message, ModelId, ProviderId, Usage};

#[allow(dead_code)]
pub(crate) mod codec;

#[derive(Debug, thiserror::Error)]
pub enum SessionWireError {
    #[error("invalid session payload: {0}")]
    InvalidPayload(String),
}

fn invalid_json_payload(error: impl fmt::Display) -> SessionWireError {
    SessionWireError::InvalidPayload(error.to_string())
}

fn parse_session_raw(bytes: &[u8]) -> Result<Arc<RawValue>, SessionWireError> {
    parse_raw_value(bytes).map_err(invalid_json_payload)
}

fn deserialize_raw<T: DeserializeOwned>(raw: &RawValue) -> Result<T, SessionWireError> {
    let mut de = serde_json::Deserializer::from_str(raw.get());
    de.disable_recursion_limit();
    let value = T::deserialize(&mut de).map_err(invalid_json_payload)?;
    de.end().map_err(invalid_json_payload)?;
    Ok(value)
}

fn serialize_raw<T: ?Sized + Serialize>(value: &T) -> Result<Arc<RawValue>, SessionWireError> {
    let bytes = serde_json::to_vec(value).map_err(invalid_json_payload)?;
    parse_session_raw(&bytes)
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ForkPosition {
    #[default]
    Before,
    At,
}

#[derive(Debug, Clone)]
pub struct AgentMessage(Arc<AgentMessageKind>);

#[derive(Debug)]
enum AgentMessageKind {
    Standard {
        message: Message,
        original: Option<Arc<RawValue>>,
        display_text_cache: OnceLock<Option<String>>,
    },
    Custom {
        role: String,
        raw: Arc<RawValue>,
    },
}

#[derive(Deserialize)]
struct MessageHead {
    role: String,
}

impl AgentMessage {
    pub fn from_message(message: Message) -> Result<Self, SessionWireError> {
        match message {
            message @ Message::Custom(_) => Self::custom(serialize_raw(&message)?),
            message => Ok(Self(Arc::new(AgentMessageKind::Standard {
                message,
                original: None,
                display_text_cache: OnceLock::new(),
            }))),
        }
    }

    pub fn custom(raw: Arc<RawValue>) -> Result<Self, SessionWireError> {
        let MessageHead { role } = deserialize_raw(raw.as_ref())?;
        if matches!(
            role.as_str(),
            "system" | "user" | "assistant" | "toolResult"
        ) {
            let message = deserialize_raw(raw.as_ref())?;
            Ok(Self(Arc::new(AgentMessageKind::Standard {
                message,
                original: Some(raw),
                display_text_cache: OnceLock::new(),
            })))
        } else {
            Ok(Self(Arc::new(AgentMessageKind::Custom { role, raw })))
        }
    }

    #[doc(hidden)]
    pub fn from_shared_raw_json(
        source: Arc<[u8]>,
        range: Range<usize>,
    ) -> Result<Self, SessionWireError> {
        let bytes = source
            .get(range)
            .ok_or_else(|| SessionWireError::InvalidPayload("invalid shared JSON range".into()))?;
        Self::custom(parse_session_raw(bytes)?)
    }

    pub fn role(&self) -> &str {
        match self.0.as_ref() {
            AgentMessageKind::Standard {
                message: Message::System(_),
                ..
            } => "system",
            AgentMessageKind::Standard {
                message: Message::User(_),
                ..
            } => "user",
            AgentMessageKind::Standard {
                message: Message::Assistant(_),
                ..
            } => "assistant",
            AgentMessageKind::Standard {
                message: Message::ToolResult(_),
                ..
            } => "toolResult",
            AgentMessageKind::Standard {
                message: Message::Custom(_),
                ..
            } => "custom",
            AgentMessageKind::Custom { role, .. } => role,
        }
    }

    pub fn as_standard(&self) -> Option<&Message> {
        match self.0.as_ref() {
            AgentMessageKind::Standard { message, .. } => Some(message),
            _ => None,
        }
    }

    pub fn as_custom(&self) -> Option<&Arc<RawValue>> {
        match self.0.as_ref() {
            AgentMessageKind::Custom { raw, .. } => Some(raw),
            _ => None,
        }
    }

    #[doc(hidden)]
    pub fn ptr_eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    #[doc(hidden)]
    pub fn shares_replay_source_with(&self, other: &Self) -> bool {
        matches!((self.wire_raw(), other.wire_raw()), (Some(a), Some(b)) if Arc::ptr_eq(a,b))
    }

    #[doc(hidden)]
    pub fn compact_replay_source(&self) -> Result<Self, SessionWireError> {
        match self.0.as_ref() {
            AgentMessageKind::Standard {
                message,
                original: Some(raw),
                display_text_cache,
            } => {
                let cache = OnceLock::new();
                if let Some(cached) = display_text_cache.get() {
                    let _ = cache.set(cached.clone());
                }
                Ok(Self(Arc::new(AgentMessageKind::Standard {
                    message: message.clone(),
                    original: Some(Arc::from(raw.as_ref().to_owned())),
                    display_text_cache: cache,
                })))
            }
            AgentMessageKind::Standard { original: None, .. } => Ok(self.clone()),
            AgentMessageKind::Custom { role, raw } => {
                Ok(Self(Arc::new(AgentMessageKind::Custom {
                    role: role.clone(),
                    raw: Arc::from(raw.as_ref().to_owned()),
                })))
            }
        }
    }

    pub fn with_display_text(
        message: Message,
        display_text: impl Into<String>,
    ) -> Result<Self, SessionWireError> {
        if !matches!(message, Message::User(_)) {
            return Err(SessionWireError::InvalidPayload(
                "display text can only annotate a user message".into(),
            ));
        }
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Metadata {
            display_text: String,
        }
        let raw = serialize_raw(&message)?;
        let metadata = serialize_raw(&Metadata {
            display_text: display_text.into(),
        })?;
        Self::custom(rewrite_object_member(&raw, "piRs", &metadata)?)
    }

    pub fn display_text(&self) -> Option<&str> {
        match self.0.as_ref() {
            AgentMessageKind::Standard {
                original,
                display_text_cache,
                ..
            } => display_text_cache
                .get_or_init(|| original.as_ref().and_then(display_text_from_raw))
                .as_deref(),
            _ => None,
        }
    }

    fn wire_raw(&self) -> Option<&Arc<RawValue>> {
        match self.0.as_ref() {
            AgentMessageKind::Standard { original, .. } => original.as_ref(),
            AgentMessageKind::Custom { raw, .. } => Some(raw),
        }
    }

    fn to_raw(&self) -> Result<Arc<RawValue>, SessionWireError> {
        if let Some(raw) = self.wire_raw() {
            return Ok(Arc::clone(raw));
        }
        match self.0.as_ref() {
            AgentMessageKind::Standard { message, .. } => serialize_raw(message),
            _ => unreachable!(),
        }
    }
}

impl PartialEq for AgentMessage {
    fn eq(&self, other: &Self) -> bool {
        match (self.0.as_ref(), other.0.as_ref()) {
            (
                AgentMessageKind::Standard { message: a, .. },
                AgentMessageKind::Standard { message: b, .. },
            ) => a == b,
            (AgentMessageKind::Custom { raw: a, .. }, AgentMessageKind::Custom { raw: b, .. }) => {
                a.get() == b.get()
            }
            _ => false,
        }
    }
}

impl Serialize for AgentMessage {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.0.as_ref() {
            AgentMessageKind::Standard {
                message, original, ..
            } => match original {
                Some(raw) => raw.serialize(serializer),
                None => message.serialize(serializer),
            },
            AgentMessageKind::Custom { raw, .. } => raw.serialize(serializer),
        }
    }
}
impl<'de> Deserialize<'de> for AgentMessage {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::custom(Arc::<RawValue>::deserialize(deserializer)?).map_err(serde::de::Error::custom)
    }
}

struct RawMember {
    raw_name: String,
    name: String,
    value: Arc<RawValue>,
}

struct RawObject(Vec<RawMember>);

fn raw_object(raw: &RawValue) -> Result<RawObject, SessionWireError> {
    let bytes = raw.get().as_bytes();
    if bytes.first() != Some(&b'{') {
        return Err(SessionWireError::InvalidPayload(
            "session value must be an object".into(),
        ));
    }
    let mut offset = 1;
    let mut members = Vec::new();
    loop {
        skip_whitespace(bytes, &mut offset);
        if bytes.get(offset) == Some(&b'}') {
            offset += 1;
            break;
        }
        let name_start = offset;
        let name_end = string_end(bytes, name_start)?;
        let raw_name = std::str::from_utf8(&bytes[name_start..name_end])
            .map_err(invalid_json_payload)?
            .to_owned();
        let name = serde_json::from_str(&raw_name).map_err(invalid_json_payload)?;
        offset = name_end;
        skip_whitespace(bytes, &mut offset);
        if bytes.get(offset) != Some(&b':') {
            return Err(SessionWireError::InvalidPayload(
                "session object member is missing ':'".into(),
            ));
        }
        offset += 1;
        skip_whitespace(bytes, &mut offset);
        let mut values =
            serde_json::Deserializer::from_slice(&bytes[offset..]).into_iter::<Box<RawValue>>();
        let value = values
            .next()
            .ok_or_else(|| SessionWireError::InvalidPayload("missing object value".into()))?
            .map_err(invalid_json_payload)?;
        offset += values.byte_offset();
        members.push(RawMember {
            raw_name,
            name,
            value: Arc::from(value),
        });
        skip_whitespace(bytes, &mut offset);
        match bytes.get(offset) {
            Some(b',') => offset += 1,
            Some(b'}') => {
                offset += 1;
                break;
            }
            _ => {
                return Err(SessionWireError::InvalidPayload(
                    "invalid session object separator".into(),
                ));
            }
        }
    }
    skip_whitespace(bytes, &mut offset);
    if offset != bytes.len() {
        return Err(SessionWireError::InvalidPayload(
            "trailing session object data".into(),
        ));
    }
    Ok(RawObject(members))
}

fn skip_whitespace(bytes: &[u8], offset: &mut usize) {
    while bytes
        .get(*offset)
        .is_some_and(|byte| byte.is_ascii_whitespace())
    {
        *offset += 1;
    }
}

fn string_end(bytes: &[u8], start: usize) -> Result<usize, SessionWireError> {
    if bytes.get(start) != Some(&b'"') {
        return Err(SessionWireError::InvalidPayload(
            "session object member name must be a string".into(),
        ));
    }
    let mut offset = start + 1;
    while let Some(byte) = bytes.get(offset) {
        match byte {
            b'\\' => offset += 2,
            b'"' => return Ok(offset + 1),
            _ => offset += 1,
        }
    }
    Err(SessionWireError::InvalidPayload(
        "unterminated session object member name".into(),
    ))
}

fn rewrite_object_member(
    raw: &RawValue,
    target: &str,
    replacement: &RawValue,
) -> Result<Arc<RawValue>, SessionWireError> {
    let object = raw_object(raw)?;
    let occurrences = object
        .0
        .iter()
        .filter(|member| member.name == target)
        .count();
    if occurrences > 1 {
        return Err(SessionWireError::InvalidPayload(format!(
            "duplicate session object member: {target}"
        )));
    }
    let mut output = Vec::with_capacity(raw.get().len() + replacement.get().len());
    output.push(b'{');
    let mut emitted = false;
    for (index, member) in object.0.iter().enumerate() {
        if index > 0 {
            output.push(b',');
        }
        output.extend_from_slice(member.raw_name.as_bytes());
        output.push(b':');
        if member.name == target {
            output.extend_from_slice(replacement.get().as_bytes());
            emitted = true;
        } else {
            output.extend_from_slice(member.value.get().as_bytes());
        }
    }
    if !emitted {
        if !object.0.is_empty() {
            output.push(b',');
        }
        output.extend_from_slice(
            serde_json::to_string(target)
                .map_err(invalid_json_payload)?
                .as_bytes(),
        );
        output.push(b':');
        output.extend_from_slice(replacement.get().as_bytes());
    }
    output.push(b'}');
    parse_session_raw(&output)
}
fn display_text_from_raw(raw: &Arc<RawValue>) -> Option<String> {
    let metadata = raw_object(raw)
        .ok()?
        .0
        .into_iter()
        .rev()
        .find(|member| member.name == "piRs")?
        .value;
    raw_object(&metadata)
        .ok()?
        .0
        .into_iter()
        .rev()
        .find(|member| member.name == "displayText")
        .and_then(|member| deserialize_raw(member.value.as_ref()).ok())
}
fn raw_i64_member(raw: &RawValue, name: &str) -> Result<Option<i64>, SessionWireError> {
    raw_object(raw)?
        .0
        .into_iter()
        .rev()
        .find(|member| member.name == name)
        .map(|member| deserialize_raw(member.value.as_ref()))
        .transpose()
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MessageEntry {
    pub message: AgentMessage,
    #[serde(default, skip_serializing_if = "is_false")]
    pub terminate: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelChangeEntry {
    pub provider: ProviderId,
    pub model_id: ModelId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThinkingLevelEntry {
    pub thinking_level: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActiveToolsEntry {
    pub active_tool_names: Vec<String>,
}

/// A complete, validated system-message snapshot, retaining wire extensions such
/// as tool declarations rather than reducing the checkpoint to rendered text.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(transparent)]
pub struct SystemMessageSnapshot(AgentMessage);

impl SystemMessageSnapshot {
    pub fn new(message: AgentMessage) -> Result<Self, SessionWireError> {
        if message.role() != "system" {
            return Err(SessionWireError::InvalidPayload(
                "compaction systemMessage must have the system role".into(),
            ));
        }
        Ok(Self(message))
    }

    pub fn as_message(&self) -> &AgentMessage {
        &self.0
    }

    pub fn timestamp_ms(&self) -> Option<i64> {
        match self.0.as_standard() {
            Some(Message::System(message)) => Some(message.timestamp_ms),
            _ => self
                .0
                .as_custom()
                .and_then(|raw| raw_i64_member(raw, "timestamp").ok().flatten()),
        }
    }

    /// Bind a newly appended checkpoint snapshot to its authoritative entry time.
    /// Existing replayed records are not rewritten.
    pub fn with_timestamp(&self, timestamp_ms: i64) -> Result<Self, SessionWireError> {
        let raw = self.0.to_raw()?;
        let timestamp = serialize_raw(&timestamp_ms)?;
        Self::new(AgentMessage::custom(rewrite_object_member(
            &raw,
            "timestamp",
            &timestamp,
        )?)?)
    }
}

impl<'de> Deserialize<'de> for SystemMessageSnapshot {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::new(AgentMessage::deserialize(deserializer)?).map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompactionEntry {
    /// Exact source cut boundary, which may have no model-visible messages.
    /// Older v4 checkpoints infer a boundary from retained snapshots instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_kept_entry_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_hook: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_message: Option<SystemMessageSnapshot>,
    pub summary: String,
    #[serde(default)]
    pub retained_tail: Vec<AgentMessage>,
    /// Original journal IDs for retained snapshots; absent in older v4 checkpoints.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub retained_entry_ids: Vec<Option<String>>,
    pub tokens_before: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<Arc<RawValue>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
}

impl PartialEq for CompactionEntry {
    fn eq(&self, other: &Self) -> bool {
        self.first_kept_entry_id == other.first_kept_entry_id
            && self.from_hook == other.from_hook
            && self.system_message == other.system_message
            && self.summary == other.summary
            && self.retained_tail == other.retained_tail
            && self.retained_entry_ids == other.retained_entry_ids
            && self.tokens_before == other.tokens_before
            && option_document_eq(&self.details, &other.details)
            && self.usage == other.usage
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BranchSummaryEntry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_hook: Option<bool>,
    pub from_id: String,
    pub summary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<Arc<RawValue>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
}

impl PartialEq for BranchSummaryEntry {
    fn eq(&self, other: &Self) -> bool {
        self.from_hook == other.from_hook
            && self.from_id == other.from_id
            && self.summary == other.summary
            && option_document_eq(&self.details, &other.details)
            && self.usage == other.usage
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CustomEntry {
    pub custom_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Arc<RawValue>>,
}

impl PartialEq for CustomEntry {
    fn eq(&self, other: &Self) -> bool {
        self.custom_type == other.custom_type && option_document_eq(&self.data, &other.data)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CustomMessageEntry {
    pub custom_type: String,
    #[serde(default)]
    pub content: CustomMessageContent,
    #[serde(default)]
    pub display: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<Arc<RawValue>>,
}

impl PartialEq for CustomMessageEntry {
    fn eq(&self, other: &Self) -> bool {
        self.custom_type == other.custom_type
            && self.content == other.content
            && self.display == other.display
            && option_document_eq(&self.details, &other.details)
    }
}

impl CustomMessageEntry {
    pub fn to_message(&self, timestamp_ms: i64) -> Message {
        Message::custom(CustomMessage {
            custom_type: self.custom_type.clone(),
            content: self.content.clone(),
            display: self.display,
            details: self.details.clone(),
            timestamp_ms,
        })
    }
}

/// An append-only, branch-local change to a message's provider-visible content.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextEditEntry {
    pub target_id: String,
    #[serde(deserialize_with = "super::required_nullable::deserialize")]
    pub replacement: Option<ContextEditReplacement>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ContextEditReplacement {
    pub content: CustomMessageContent,
}

impl ContextEditEntry {
    /// Apply content only, retaining role, usage, signatures and unknown wire fields.
    pub fn apply(&self, message: &AgentMessage) -> Result<Option<AgentMessage>, SessionWireError> {
        let Some(replacement) = self.replacement.as_ref() else {
            return Ok(None);
        };
        let raw = message.to_raw()?;
        let content = match &replacement.content {
            CustomMessageContent::Text(text)
                if matches!(message.role(), "assistant" | "toolResult") =>
            {
                CustomMessageContent::Blocks(vec![crate::ContentBlock::Text(
                    crate::TextContent::new(text.clone()),
                )])
            }
            content => content.clone(),
        };
        let content = serialize_raw(&content)?;
        // Journal admission validates content against the target role.
        AgentMessage::custom(rewrite_object_member(&raw, "content", &content)?).map(Some)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SessionEntry {
    Message(MessageEntry),
    CustomMessage(CustomMessageEntry),
    ModelChange(ModelChangeEntry),
    ThinkingLevelChange(ThinkingLevelEntry),
    ActiveToolsChange(ActiveToolsEntry),
    Compaction(CompactionEntry),
    BranchSummary(BranchSummaryEntry),
    Custom(CustomEntry),
    ContextEdit(ContextEditEntry),
}

fn decode_session_entry(raw: &RawValue) -> Result<SessionEntry, SessionWireError> {
    #[derive(Deserialize)]
    struct EntryHead {
        #[serde(rename = "type")]
        entry_type: SessionEntryType,
    }

    let head: EntryHead = deserialize_raw(raw)?;
    match head.entry_type {
        SessionEntryType::Message => deserialize_raw(raw).map(SessionEntry::Message),
        SessionEntryType::CustomMessage => deserialize_raw(raw).map(SessionEntry::CustomMessage),
        SessionEntryType::ModelChange => deserialize_raw(raw).map(SessionEntry::ModelChange),
        SessionEntryType::ThinkingLevelChange => {
            deserialize_raw(raw).map(SessionEntry::ThinkingLevelChange)
        }
        SessionEntryType::ActiveToolsChange => {
            deserialize_raw(raw).map(SessionEntry::ActiveToolsChange)
        }
        SessionEntryType::Compaction => deserialize_raw(raw).map(SessionEntry::Compaction),
        SessionEntryType::BranchSummary => deserialize_raw(raw).map(SessionEntry::BranchSummary),
        SessionEntryType::Custom => deserialize_raw(raw).map(SessionEntry::Custom),
        SessionEntryType::ContextEdit => deserialize_raw(raw).map(SessionEntry::ContextEdit),
    }
}

impl<'de> Deserialize<'de> for SessionEntry {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = Arc::<RawValue>::deserialize(deserializer)?;
        decode_session_entry(&raw).map_err(serde::de::Error::custom)
    }
}

impl SessionEntry {
    pub fn message(message: impl Into<AgentMessage>) -> Self {
        Self::Message(MessageEntry {
            message: message.into(),
            terminate: false,
        })
    }

    pub fn custom_message(message: CustomMessage) -> Self {
        Self::CustomMessage(CustomMessageEntry {
            custom_type: message.custom_type,
            content: message.content,
            display: message.display,
            details: message.details,
        })
    }

    pub fn clone_custom_message(message: &CustomMessage) -> Self {
        Self::custom_message(message.clone())
    }

    pub fn entry_type(&self) -> SessionEntryType {
        match self {
            Self::Message(_) => SessionEntryType::Message,
            Self::CustomMessage(_) => SessionEntryType::CustomMessage,
            Self::ModelChange(_) => SessionEntryType::ModelChange,
            Self::ThinkingLevelChange(_) => SessionEntryType::ThinkingLevelChange,
            Self::ActiveToolsChange(_) => SessionEntryType::ActiveToolsChange,
            Self::Compaction(_) => SessionEntryType::Compaction,
            Self::BranchSummary(_) => SessionEntryType::BranchSummary,
            Self::Custom(_) => SessionEntryType::Custom,
            Self::ContextEdit(_) => SessionEntryType::ContextEdit,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionEntryType {
    Message,
    CustomMessage,
    ModelChange,
    ThinkingLevelChange,
    ActiveToolsChange,
    Compaction,
    BranchSummary,
    Custom,
    ContextEdit,
}

pub type SharedSessionEntry = Arc<SessionEntry>;
pub type SharedSessionRecord = Arc<SessionRecord>;

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProvisionedEntry {
    pub id: String,
    #[serde(flatten)]
    pub entry: SharedSessionEntry,
}

impl<'de> Deserialize<'de> for ProvisionedEntry {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Head {
            id: String,
        }

        let raw = Arc::<RawValue>::deserialize(deserializer)?;
        let head: Head = deserialize_raw(&raw).map_err(serde::de::Error::custom)?;
        let entry = decode_session_entry(&raw).map_err(serde::de::Error::custom)?;
        Ok(Self {
            id: head.id,
            entry: Arc::new(entry),
        })
    }
}

#[derive(Debug)]
pub struct SessionRecord {
    pub id: String,
    pub seq: u64,
    pub parent_id: Option<String>,
    pub timestamp_ms: i64,
    pub entry: SharedSessionEntry,
    /// Exact authoritative Pi v4 physical entry record when replayed or committed.
    #[doc(hidden)]
    pub raw: Option<Arc<RawValue>>,
}

impl<'de> Deserialize<'de> for SessionRecord {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Fields {
            id: String,
            seq: u64,
            #[serde(deserialize_with = "super::required_nullable::deserialize")]
            parent_id: Option<String>,
            #[serde(rename = "timestamp", with = "super::iso_timestamp_ms")]
            timestamp_ms: i64,
        }

        let raw = Arc::<RawValue>::deserialize(deserializer)?;
        let fields: Fields = deserialize_raw(&raw).map_err(serde::de::Error::custom)?;
        let entry = decode_session_entry(&raw).map_err(serde::de::Error::custom)?;
        Ok(Self {
            id: fields.id,
            seq: fields.seq,
            parent_id: fields.parent_id,
            timestamp_ms: fields.timestamp_ms,
            entry: Arc::new(entry),
            raw: None,
        })
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SessionRecordKnown<'a> {
    id: &'a str,
    seq: u64,
    parent_id: &'a Option<String>,
    #[serde(rename = "timestamp", with = "super::iso_timestamp_ms")]
    timestamp_ms: i64,
    #[serde(flatten)]
    entry: &'a SessionEntry,
}

impl Serialize for SessionRecord {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let known = serialize_raw(&SessionRecordKnown {
            id: &self.id,
            seq: self.seq,
            parent_id: &self.parent_id,
            timestamp_ms: self.timestamp_ms,
            entry: self.entry.as_ref(),
        })
        .map_err(serde::ser::Error::custom)?;
        let known = raw_object(&known).map_err(serde::ser::Error::custom)?;
        let known_names = known
            .0
            .iter()
            .map(|member| member.name.as_str())
            .collect::<HashSet<_>>();
        let unknown = self
            .raw
            .as_ref()
            .map(|raw| raw_object(raw).map_err(serde::ser::Error::custom))
            .transpose()?;
        let unknown_len = unknown.as_ref().map_or(0, |object| object.0.len());
        let mut map = serializer.serialize_map(Some(known.0.len() + unknown_len))?;
        if let Some(unknown) = unknown {
            for member in unknown.0 {
                if matches!(member.name.as_str(), "kind" | "lane")
                    || known_names.contains(member.name.as_str())
                {
                    continue;
                }
                map.serialize_entry(&member.name, member.value.as_ref())?;
            }
        }
        for member in known.0 {
            map.serialize_entry(&member.name, member.value.as_ref())?;
        }
        map.end()
    }
}

impl PartialEq for SessionRecord {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
            && self.seq == other.seq
            && self.parent_id == other.parent_id
            && self.timestamp_ms == other.timestamp_ms
            && self.entry == other.entry
    }
}

/// Model-visible messages paired with their original journal entry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectedSessionEntry {
    pub source_entry: SharedSessionRecord,
    pub messages: Vec<AgentMessage>,
}

impl SessionRecord {
    pub fn provisioned(&self) -> ProvisionedEntry {
        ProvisionedEntry {
            id: self.id.clone(),
            entry: Arc::clone(&self.entry),
        }
    }

    #[doc(hidden)]
    pub fn raw_document(&self) -> Option<&Arc<RawValue>> {
        self.raw.as_ref()
    }

    #[doc(hidden)]
    pub fn with_raw_document(&self, raw: Arc<RawValue>) -> Self {
        Self {
            id: self.id.clone(),
            seq: self.seq,
            parent_id: self.parent_id.clone(),
            timestamp_ms: self.timestamp_ms,
            entry: Arc::clone(&self.entry),
            raw: Some(raw),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CompactionReason {
    Manual,
    Threshold,
    Overflow,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompactionSettings {
    pub enabled: bool,
    pub reserve_tokens: u64,
    pub keep_recent_tokens: u64,
}

impl Default for CompactionSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            reserve_tokens: 16_384,
            keep_recent_tokens: 20_000,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileOperations {
    pub read: HashSet<String>,
    pub written: HashSet<String>,
    pub edited: HashSet<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CompactionPreparation {
    /// Source entry selected by the cut algorithm, independently of visible retention.
    pub first_kept_entry_id: Option<String>,
    pub messages_to_summarize: Vec<AgentMessage>,
    pub turn_prefix_messages: Vec<AgentMessage>,
    pub retained_tail: Vec<AgentMessage>,
    pub is_split_turn: bool,
    pub tokens_before: u64,
    pub previous_summary: Option<String>,
    pub file_ops: FileOperations,
    pub settings: CompactionSettings,
}

fn is_false(value: &bool) -> bool {
    !value
}

fn option_document_eq(left: &Option<Arc<RawValue>>, right: &Option<Arc<RawValue>>) -> bool {
    match (left, right) {
        (Some(left), Some(right)) => left.get() == right.get(),
        (None, None) => true,
        _ => false,
    }
}
