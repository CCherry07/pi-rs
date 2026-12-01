use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

use crate::{ModelId, ProviderId, StopReason, ToolCallId, Usage};

#[allow(dead_code)]
pub(crate) mod codec;

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "role", rename_all = "camelCase")]
pub enum Message {
    System(SystemMessage),
    User(UserMessage),
    Assistant(Arc<AssistantMessage>),
    ToolResult(Arc<ToolResultMessage>),
    Custom(Arc<CustomMessage>),
}

impl<'de> Deserialize<'de> for Message {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Head {
            role: String,
        }
        let raw = Arc::<RawValue>::deserialize(deserializer)?;
        let Head { role } = deserialize_raw(raw.as_ref()).map_err(serde::de::Error::custom)?;
        match role.as_str() {
            "system" => deserialize_raw(raw.as_ref()).map(Self::System),
            "user" => deserialize_raw(raw.as_ref()).map(Self::User),
            "assistant" => deserialize_raw(raw.as_ref()).map(Self::assistant),
            "toolResult" => deserialize_raw(raw.as_ref()).map(Self::tool_result),
            "custom" => deserialize_raw(raw.as_ref()).map(Self::custom),
            _ => Err(serde_json::Error::io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "unsupported message role",
            ))),
        }
        .map_err(serde::de::Error::custom)
    }
}

impl Message {
    pub fn assistant(message: AssistantMessage) -> Self {
        Self::Assistant(Arc::new(message))
    }

    pub fn tool_result(message: ToolResultMessage) -> Self {
        Self::ToolResult(Arc::new(message))
    }

    pub fn custom(message: CustomMessage) -> Self {
        Self::Custom(Arc::new(message))
    }

    pub fn is_assistant(&self) -> bool {
        matches!(self, Self::Assistant(_))
    }

    /// Projects an agent-level extension message into the provider message
    /// vocabulary. Custom messages intentionally remain distinct in agent
    /// state, lifecycle events, and session storage until this seam.
    pub fn into_provider_message(self) -> Self {
        match self {
            Self::Custom(message) => {
                let (content, timestamp_ms) = match Arc::try_unwrap(message) {
                    Ok(message) => (message.content.into_blocks(), message.timestamp_ms),
                    Err(message) => (message.content.to_blocks(), message.timestamp_ms),
                };
                Self::User(UserMessage {
                    content,
                    timestamp_ms,
                })
            }
            message => message,
        }
    }
}

/// Instructions at a point in the transcript. Sections retain insertion order;
/// `None` removes a previously declared section. This is not user content.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SystemMessage {
    #[serde(
        deserialize_with = "deserialize_user_content",
        serialize_with = "serialize_system_content"
    )]
    pub content: Vec<ContentBlock>,
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        with = "crate::serde_support::ordered_sections"
    )]
    pub sections: Vec<(String, Option<String>)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools_added: Option<Vec<crate::ToolDeclaration>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools_removed: Option<Vec<crate::ToolReference>>,
    #[serde(rename = "timestamp")]
    pub timestamp_ms: i64,
}

impl SystemMessage {
    pub fn text(text: impl Into<String>, timestamp_ms: i64) -> Self {
        Self {
            content: vec![ContentBlock::Text(TextContent::new(text))],
            sections: Vec::new(),
            tools_added: None,
            tools_removed: None,
            timestamp_ms,
        }
    }

    /// Replay tool deltas in insertion order, with removal before addition.
    pub fn current_tools<'a>(
        messages: impl IntoIterator<Item = &'a Message>,
    ) -> Vec<crate::ToolDeclaration> {
        let mut tools: Vec<crate::ToolDeclaration> = Vec::new();
        for message in messages {
            let Message::System(message) = message else {
                continue;
            };
            for removed in message.tools_removed.iter().flatten() {
                tools.retain(|tool| tool.name != removed.name);
            }
            for added in message.tools_added.iter().flatten() {
                if let Some(existing) = tools.iter_mut().find(|tool| tool.name == added.name) {
                    *existing = added.clone();
                } else {
                    tools.push(added.clone());
                }
            }
        }
        tools
    }

    pub fn render(&self) -> String {
        std::iter::once(self.instruction_text())
            .chain(self.sections.iter().filter_map(|(_, text)| text.clone()))
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n")
    }

    /// Resolve append-only instruction text and ordered section replacements.
    pub fn fold(base: &str, messages: &[Message]) -> String {
        let mut content = vec![base.to_owned()];
        let mut sections: Vec<(String, String)> = Vec::new();
        for message in messages {
            let Message::System(message) = message else {
                continue;
            };
            content.push(message.instruction_text());
            for (name, value) in &message.sections {
                if let Some(index) = sections.iter().position(|(key, _)| key == name) {
                    if let Some(value) = value {
                        sections[index].1.clone_from(value);
                    } else {
                        sections.remove(index);
                    }
                } else if let Some(value) = value {
                    sections.push((name.clone(), value.clone()));
                }
            }
        }
        content.extend(sections.into_iter().map(|(_, value)| value));
        content
            .into_iter()
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n")
    }

    pub fn instruction_text(&self) -> String {
        self.content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text(text) => Some(text.text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

fn serialize_system_content<S: serde::Serializer>(
    content: &[ContentBlock],
    serializer: S,
) -> Result<S::Ok, S::Error> {
    match content {
        [] => serializer.serialize_str(""),
        [ContentBlock::Text(text)] if text.text_signature.is_none() => {
            serializer.serialize_str(&text.text)
        }
        blocks => blocks.serialize(serializer),
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserMessage {
    #[serde(deserialize_with = "deserialize_user_content")]
    pub content: Vec<ContentBlock>,
    #[serde(rename = "timestamp")]
    pub timestamp_ms: i64,
}

impl UserMessage {
    pub fn text(text: impl Into<String>, timestamp_ms: i64) -> Self {
        Self {
            content: vec![ContentBlock::Text(TextContent::new(text))],
            timestamp_ms,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(untagged)]
pub enum CustomMessageContent {
    Text(String),
    Blocks(Vec<ContentBlock>),
}

impl<'de> Deserialize<'de> for CustomMessageContent {
    /// Streams strings and block arrays directly. An untagged derive would buffer the
    /// input first, and buffered content cannot carry the raw blocks `ContentBlock` reads.
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = CustomMessageContent;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a string or an array of content blocks")
            }

            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
                Ok(CustomMessageContent::Text(value.to_string()))
            }

            fn visit_string<E: serde::de::Error>(self, value: String) -> Result<Self::Value, E> {
                Ok(CustomMessageContent::Text(value))
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                let mut blocks = Vec::new();
                while let Some(block) = seq.next_element()? {
                    blocks.push(block);
                }
                Ok(CustomMessageContent::Blocks(blocks))
            }
        }
        deserializer.deserialize_any(Visitor)
    }
}

impl Default for CustomMessageContent {
    fn default() -> Self {
        Self::Blocks(Vec::new())
    }
}

impl CustomMessageContent {
    pub fn into_blocks(self) -> Vec<ContentBlock> {
        match self {
            Self::Text(text) => vec![ContentBlock::Text(TextContent::new(text))],
            Self::Blocks(blocks) => blocks,
        }
    }

    pub fn to_blocks(&self) -> Vec<ContentBlock> {
        match self {
            Self::Text(text) => vec![ContentBlock::Text(TextContent::new(text.clone()))],
            Self::Blocks(blocks) => blocks.clone(),
        }
    }
}

/// Extension-supplied custom message fields before the host assigns time.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CustomMessageInput {
    pub custom_type: String,
    #[serde(default)]
    pub content: CustomMessageContent,
    #[serde(default)]
    pub display: bool,
    pub details: Option<Arc<RawValue>>,
}

impl PartialEq for CustomMessageInput {
    fn eq(&self, other: &Self) -> bool {
        self.custom_type == other.custom_type
            && self.content == other.content
            && self.display == other.display
            && option_document_eq(&self.details, &other.details)
    }
}

impl CustomMessageInput {
    pub fn into_message(self, timestamp_ms: i64) -> CustomMessage {
        CustomMessage {
            custom_type: self.custom_type,
            content: self.content,
            display: self.display,
            details: self.details,
            timestamp_ms,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CustomMessage {
    pub custom_type: String,
    #[serde(default)]
    pub content: CustomMessageContent,
    #[serde(default)]
    pub display: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<Arc<RawValue>>,
    #[serde(rename = "timestamp")]
    pub timestamp_ms: i64,
}

impl PartialEq for CustomMessage {
    fn eq(&self, other: &Self) -> bool {
        self.custom_type == other.custom_type
            && self.content == other.content
            && self.display == other.display
            && option_document_eq(&self.details, &other.details)
            && self.timestamp_ms == other.timestamp_ms
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssistantMessage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// Requested Pi level, independent of the provider-specific mapped level.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_level: Option<crate::ThinkingLevel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_thinking_level: Option<String>,
    pub content: Vec<ContentBlock>,
    pub api: String,
    pub provider: ProviderId,
    pub model: ModelId,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub response_model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub response_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diagnostics: Option<Vec<Arc<RawValue>>>,
    pub usage: Usage,
    pub stop_reason: StopReason,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deferred: Option<DeferredHandle>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw_stop_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_turn: Option<bool>,
    #[serde(rename = "timestamp")]
    pub timestamp_ms: i64,
}

impl PartialEq for AssistantMessage {
    fn eq(&self, other: &Self) -> bool {
        self.duration_ms == other.duration_ms
            && self.thinking_level == other.thinking_level
            && self.provider_thinking_level == other.provider_thinking_level
            && self.content == other.content
            && self.api == other.api
            && self.provider == other.provider
            && self.model == other.model
            && self.response_model == other.response_model
            && self.response_id == other.response_id
            && option_document_vec_eq(&self.diagnostics, &other.diagnostics)
            && self.usage == other.usage
            && self.stop_reason == other.stop_reason
            && self.error_message == other.error_message
            && self.deferred == other.deferred
            && self.raw_stop_reason == other.raw_stop_reason
            && self.end_turn == other.end_turn
            && self.timestamp_ms == other.timestamp_ms
    }
}

impl AssistantMessage {
    pub fn tool_calls(&self) -> Vec<ToolCall> {
        self.content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::ToolCall(call) => Some(call.clone()),
                _ => None,
            })
            .collect()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeferredHandle {
    pub provider: ProviderId,
    pub model_id: ModelId,
    pub api: String,
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub poll_after_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Arc<RawValue>>,
}

impl PartialEq for DeferredHandle {
    fn eq(&self, other: &Self) -> bool {
        self.provider == other.provider
            && self.model_id == other.model_id
            && self.api == other.api
            && self.id == other.id
            && self.expires_at == other.expires_at
            && self.poll_after_ms == other.poll_after_ms
            && option_document_eq(&self.data, &other.data)
    }
}

impl Eq for DeferredHandle {}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolResultMessage {
    /// Execution time, absent when the tool was rejected before execution.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    pub tool_call_id: ToolCallId,
    pub tool_name: String,
    pub content: Vec<ContentBlock>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<Arc<RawValue>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub added_tool_names: Option<Vec<String>>,
    pub is_error: bool,
    #[serde(rename = "timestamp")]
    pub timestamp_ms: i64,
}

impl PartialEq for ToolResultMessage {
    fn eq(&self, other: &Self) -> bool {
        self.duration_ms == other.duration_ms
            && self.tool_call_id == other.tool_call_id
            && self.tool_name == other.tool_name
            && self.content == other.content
            && option_document_eq(&self.details, &other.details)
            && self.usage == other.usage
            && self.added_tool_names == other.added_tool_names
            && self.is_error == other.is_error
            && self.timestamp_ms == other.timestamp_ms
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum ContentBlock {
    Text(TextContent),
    Thinking(ThinkingContent),
    Image(ImageContent),
    ToolCall(ToolCall),
}

impl<'de> Deserialize<'de> for ContentBlock {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Head {
            #[serde(rename = "type")]
            block_type: String,
        }
        let raw = Arc::<RawValue>::deserialize(deserializer)?;
        let Head { block_type } =
            deserialize_raw(raw.as_ref()).map_err(serde::de::Error::custom)?;
        match block_type.as_str() {
            "text" => deserialize_raw(raw.as_ref()).map(Self::Text),
            "thinking" => deserialize_raw(raw.as_ref()).map(Self::Thinking),
            "image" => deserialize_raw(raw.as_ref()).map(Self::Image),
            "toolCall" => deserialize_raw(raw.as_ref()).map(Self::ToolCall),
            _ => Err(serde_json::Error::io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "unsupported content block type",
            ))),
        }
        .map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TextContent {
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text_signature: Option<String>,
}

impl TextContent {
    pub fn new(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            text_signature: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThinkingContent {
    pub thinking: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking_signature: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub redacted: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImageContent {
    pub data: String,
    pub mime_type: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolCall {
    pub id: ToolCallId,
    pub name: String,
    pub arguments: Arc<RawValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thought_signature: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub namespace: Option<String>,
}

impl ToolCall {
    pub fn new(
        id: impl Into<ToolCallId>,
        name: impl Into<String>,
        arguments: Arc<RawValue>,
    ) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            arguments,
            thought_signature: None,
            namespace: None,
        }
    }
}

impl PartialEq for ToolCall {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
            && self.name == other.name
            && self.arguments.get() == other.arguments.get()
            && self.thought_signature == other.thought_signature
            && self.namespace == other.namespace
    }
}

fn option_document_eq(left: &Option<Arc<RawValue>>, right: &Option<Arc<RawValue>>) -> bool {
    match (left, right) {
        (Some(left), Some(right)) => left.get() == right.get(),
        (None, None) => true,
        _ => false,
    }
}

fn option_document_vec_eq(
    left: &Option<Vec<Arc<RawValue>>>,
    right: &Option<Vec<Arc<RawValue>>>,
) -> bool {
    match (left, right) {
        (Some(left), Some(right)) => {
            left.len() == right.len()
                && left
                    .iter()
                    .zip(right)
                    .all(|(left, right)| left.get() == right.get())
        }
        (None, None) => true,
        _ => false,
    }
}

fn deserialize_user_content<'de, D>(deserializer: D) -> Result<Vec<ContentBlock>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct Visitor;
    impl<'de> serde::de::Visitor<'de> for Visitor {
        type Value = Vec<ContentBlock>;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("message text or content blocks")
        }
        fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
            Ok(vec![ContentBlock::Text(TextContent::new(v))])
        }
        fn visit_string<E: serde::de::Error>(self, v: String) -> Result<Self::Value, E> {
            Ok(vec![ContentBlock::Text(TextContent::new(v))])
        }
        fn visit_seq<A: serde::de::SeqAccess<'de>>(
            self,
            mut seq: A,
        ) -> Result<Self::Value, A::Error> {
            let mut values = Vec::new();
            while let Some(value) = seq.next_element()? {
                values.push(value);
            }
            Ok(values)
        }
    }
    deserializer.deserialize_any(Visitor)
}

fn deserialize_raw<T: serde::de::DeserializeOwned>(raw: &RawValue) -> Result<T, serde_json::Error> {
    let mut de = serde_json::Deserializer::from_str(raw.get());
    de.disable_recursion_limit();
    let value = T::deserialize(&mut de)?;
    de.end()?;
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_and_redacted_thinking_have_current_pi_wire_shapes() {
        let image = ContentBlock::Image(ImageContent {
            data: "YWJj".to_string(),
            mime_type: "image/png".to_string(),
        });
        assert_eq!(
            serde_json::to_value(image).unwrap(),
            serde_json::json!({"type":"image","data":"YWJj","mimeType":"image/png"})
        );
        let redacted = ContentBlock::Thinking(ThinkingContent {
            thinking: String::new(),
            thinking_signature: Some("opaque".to_string()),
            redacted: Some(true),
        });
        assert_eq!(
            serde_json::to_value(redacted).unwrap(),
            serde_json::json!({
                "type":"thinking",
                "thinking":"",
                "thinkingSignature":"opaque",
                "redacted":true
            })
        );
    }
}
