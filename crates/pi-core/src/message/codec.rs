//! Private raw-wire preparation for the public message model.
//!
//! The public `Message` representation intentionally remains unchanged. This codec only
//! recognizes the shallow, stable message envelope and retains every nested or unknown value in
//! the original flat `JsonDocument`.

use std::io::Write;

use crate::json::{JsonBudget, JsonDocument, JsonError, JsonKind, JsonPolicy};

#[derive(Debug, thiserror::Error)]
pub(crate) enum MessageWireCodecError {
    #[error(transparent)]
    Json(#[from] JsonError),
    #[error("invalid message wire envelope: {0}")]
    Shape(&'static str),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

#[derive(Clone, Debug)]
pub(crate) struct RawMessageWire {
    pub(crate) document: JsonDocument,
    pub(crate) role: String,
    pub(crate) timestamp_ms: i64,
    pub(crate) content: JsonDocument,
}

pub(crate) struct MessageWireCodec;

impl MessageWireCodec {
    pub(crate) fn decode(
        bytes: Vec<u8>,
        policy: &'static JsonPolicy,
    ) -> Result<RawMessageWire, MessageWireCodecError> {
        let mut budget = JsonBudget::start(policy, None)?;
        let document = JsonDocument::parse_owned(bytes, &mut budget)?;
        Self::decode_document(document, &mut budget, policy)
    }

    pub(crate) fn decode_document(
        document: JsonDocument,
        scan_budget: &mut JsonBudget,
        policy: &'static JsonPolicy,
    ) -> Result<RawMessageWire, MessageWireCodecError> {
        if document.root_kind() != JsonKind::Object {
            return Err(MessageWireCodecError::Shape("message must be an object"));
        }
        let mut field_budget = JsonBudget::start(policy, Some(scan_budget.deadline()))?;
        let members = {
            let mut cursor = document.object(scan_budget)?;
            let mut members = Vec::new();
            while let Some(member) = cursor.next_member()? {
                members.push(member);
            }
            members
        };
        let mut role = None;
        let mut timestamp = None;
        let mut content = None;
        for member in members {
            let name = member.name().copy_decoded(&mut field_budget)?;
            match name.as_str() {
                "role" => set_once(&mut role, member.value().share(), "duplicate role")?,
                "timestamp" => set_once(
                    &mut timestamp,
                    member.value().share(),
                    "duplicate timestamp",
                )?,
                "content" => set_once(&mut content, member.value().share(), "duplicate content")?,
                _ => {}
            }
        }
        let role = required(role, "missing role")?;
        let role = role.root().as_str(&mut field_budget)?.into_owned();
        if !matches!(
            role.as_str(),
            "system" | "user" | "assistant" | "toolResult" | "custom"
        ) {
            return Err(MessageWireCodecError::Shape("unsupported standard role"));
        }
        let timestamp = required(timestamp, "missing timestamp")?;
        let timestamp_ms = timestamp
            .root()
            .as_i64()
            .map_err(MessageWireCodecError::Json)?;
        let content = required(content, "missing content")?;
        Ok(RawMessageWire {
            document,
            role,
            timestamp_ms,
            content,
        })
    }

    pub(crate) fn encode_noop(
        writer: &mut impl Write,
        message: &RawMessageWire,
    ) -> Result<(), MessageWireCodecError> {
        writer.write_all(message.document.as_document_bytes())?;
        Ok(())
    }
}

fn required<T>(value: Option<T>, message: &'static str) -> Result<T, MessageWireCodecError> {
    value.ok_or(MessageWireCodecError::Shape(message))
}

fn set_once<T>(
    destination: &mut Option<T>,
    value: T,
    message: &'static str,
) -> Result<(), MessageWireCodecError> {
    if destination.replace(value).is_some() {
        Err(MessageWireCodecError::Shape(message))
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::Message;

    static TEST_POLICY: JsonPolicy = JsonPolicy::new(
        "message-wire-test",
        4 * 1024 * 1024,
        4 * 1024 * 1024,
        Duration::from_secs(30),
    );

    #[test]
    fn standard_message_heads_match_serde_and_noop_preserves_extensions() {
        let bytes = br#" {"role":"user","content":[{"type":"text","text":"hi","future":{"n":1e+009}}],"timestamp":7,"future":true,"dupe":1,"dupe":2} "#.to_vec();
        let expected: Message = serde_json::from_slice(&bytes).unwrap();
        let raw = MessageWireCodec::decode(bytes.clone(), &TEST_POLICY).unwrap();
        let mut encoded = Vec::new();
        MessageWireCodec::encode_noop(&mut encoded, &raw).unwrap();

        assert_eq!(encoded, bytes);
        assert_eq!(raw.role, "user");
        assert_eq!(raw.timestamp_ms, 7);
        assert_eq!(serde_json::to_value(expected).unwrap()["role"], "user");
        assert_eq!(raw.content.root_kind(), JsonKind::Array);
        assert!(raw.document.shares_source_with(&raw.content));
    }

    #[test]
    fn known_head_duplicates_are_rejected_without_normalizing_unknown_duplicates() {
        let duplicate_role =
            br#"{"role":"user","role":"user","content":"hi","timestamp":1}"#.to_vec();
        assert!(matches!(
            MessageWireCodec::decode(duplicate_role, &TEST_POLICY),
            Err(MessageWireCodecError::Shape("duplicate role"))
        ));

        let unknown_duplicates =
            br#"{"role":"user","content":"hi","timestamp":1,"x":1,"x":2}"#.to_vec();
        let decoded = MessageWireCodec::decode(unknown_duplicates.clone(), &TEST_POLICY).unwrap();
        let mut encoded = Vec::new();
        MessageWireCodec::encode_noop(&mut encoded, &decoded).unwrap();
        assert_eq!(encoded, unknown_duplicates);
    }
}
