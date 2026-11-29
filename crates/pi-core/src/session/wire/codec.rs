//! Private raw-wire preparation for extensible agent messages.
//!
//! This module deliberately does not replace `AgentMessage`; arbitrary extension payloads remain
//! flat raw JSON while the stable role discriminator is decoded explicitly.

use std::io::Write;

use crate::json::{JsonBudget, JsonDocument, JsonError, JsonKind, JsonPolicy};
use crate::message::codec::{MessageWireCodec, MessageWireCodecError, RawMessageWire};

#[derive(Debug, thiserror::Error)]
pub(crate) enum AgentMessageWireCodecError {
    #[error(transparent)]
    Json(#[from] JsonError),
    #[error(transparent)]
    Standard(#[from] MessageWireCodecError),
    #[error("invalid agent message wire envelope: {0}")]
    Shape(&'static str),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

#[derive(Clone, Debug)]
pub(crate) struct RawAgentMessageWire {
    pub(crate) document: JsonDocument,
    pub(crate) role: String,
    pub(crate) standard: Option<RawMessageWire>,
}

pub(crate) struct AgentMessageWireCodec;

impl AgentMessageWireCodec {
    pub(crate) fn decode(
        bytes: Vec<u8>,
        policy: &'static JsonPolicy,
    ) -> Result<RawAgentMessageWire, AgentMessageWireCodecError> {
        let mut budget = JsonBudget::start(policy, None)?;
        let document = JsonDocument::parse_owned(bytes, &mut budget)?;
        if document.root_kind() != JsonKind::Object {
            return Err(AgentMessageWireCodecError::Shape(
                "agent message must be an object",
            ));
        }
        let mut field_budget = JsonBudget::start(policy, Some(budget.deadline()))?;
        let members = {
            let mut cursor = document.object(&mut budget)?;
            let mut members = Vec::new();
            while let Some(member) = cursor.next_member()? {
                members.push(member);
            }
            members
        };
        let mut role = None;
        for member in members {
            let name = member.name().copy_decoded(&mut field_budget)?;
            if name == "role" && role.replace(member.value().share()).is_some() {
                return Err(AgentMessageWireCodecError::Shape("duplicate role"));
            }
        }
        let role = role.ok_or(AgentMessageWireCodecError::Shape("missing role"))?;
        let role = role.root().as_str(&mut field_budget)?.into_owned();
        let standard = if matches!(
            role.as_str(),
            "system" | "user" | "assistant" | "toolResult"
        ) {
            Some(MessageWireCodec::decode_document(
                document.clone(),
                &mut budget,
                policy,
            )?)
        } else {
            None
        };
        Ok(RawAgentMessageWire {
            document,
            role,
            standard,
        })
    }

    pub(crate) fn encode_noop(
        writer: &mut impl Write,
        message: &RawAgentMessageWire,
    ) -> Result<(), AgentMessageWireCodecError> {
        writer.write_all(message.document.as_document_bytes())?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    static TEST_POLICY: JsonPolicy = JsonPolicy::new(
        "agent-message-wire-test",
        4 * 1024 * 1024,
        4 * 1024 * 1024,
        Duration::from_secs(30),
    );

    #[test]
    fn standard_and_extension_roles_are_distinguished_without_owning_payload_trees() {
        let standard = AgentMessageWireCodec::decode(
            br#"{"role":"user","content":"hello","timestamp":1,"future":{"x":1}}"#.to_vec(),
            &TEST_POLICY,
        )
        .unwrap();
        assert!(standard.standard.is_some());
        assert_eq!(standard.role, "user");

        let custom_bytes =
            br#" {"role":"plugin.event","content":{"deep":[[[0]]]},"n":1e+99999,"x":1,"x":2} "#
                .to_vec();
        let custom = AgentMessageWireCodec::decode(custom_bytes.clone(), &TEST_POLICY).unwrap();
        assert!(custom.standard.is_none());
        assert_eq!(custom.role, "plugin.event");
        let mut encoded = Vec::new();
        AgentMessageWireCodec::encode_noop(&mut encoded, &custom).unwrap();
        assert_eq!(encoded, custom_bytes);
    }

    #[test]
    fn custom_agent_message_accepts_100_000_depth_on_a_small_stack() {
        let handle = std::thread::Builder::new()
            .stack_size(64 * 1024)
            .spawn(|| {
                let mut bytes = br#"{"role":"plugin.deep","content":"#.to_vec();
                bytes.extend(std::iter::repeat_n(b'[', 100_000));
                bytes.push(b'0');
                bytes.extend(std::iter::repeat_n(b']', 100_000));
                bytes.push(b'}');
                let decoded = AgentMessageWireCodec::decode(bytes.clone(), &TEST_POLICY).unwrap();
                let mut encoded = Vec::new();
                AgentMessageWireCodec::encode_noop(&mut encoded, &decoded).unwrap();
                assert_eq!(encoded, bytes);
                drop(decoded);
            })
            .unwrap();
        handle.join().unwrap();
    }
}
