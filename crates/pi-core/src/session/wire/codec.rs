use crate::json::{JsonError, parse_raw_value};
use crate::message::codec::{MessageWireCodec, MessageWireCodecError, RawMessageWire};
use serde::Deserialize;
use serde_json::value::RawValue;
use std::io::Write;
use std::sync::Arc;
#[derive(Debug, thiserror::Error)]
pub(crate) enum AgentMessageWireCodecError {
    #[error(transparent)]
    Json(#[from] JsonError),
    #[error(transparent)]
    Standard(#[from] MessageWireCodecError),
    #[error(transparent)]
    Serde(#[from] serde_json::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}
#[derive(Clone, Debug)]
pub(crate) struct RawAgentMessageWire {
    pub(crate) raw: Arc<RawValue>,
    pub(crate) role: String,
    pub(crate) standard: Option<RawMessageWire>,
}
#[derive(Deserialize)]
struct Head {
    role: String,
}
pub(crate) struct AgentMessageWireCodec;
impl AgentMessageWireCodec {
    pub(crate) fn decode(
        bytes: Vec<u8>,
    ) -> Result<RawAgentMessageWire, AgentMessageWireCodecError> {
        let raw = parse_raw_value(&bytes)?;
        let mut de = serde_json::Deserializer::from_str(raw.get());
        de.disable_recursion_limit();
        let Head { role } = Head::deserialize(&mut de)?;
        de.end()?;
        let standard = if matches!(
            role.as_str(),
            "system" | "user" | "assistant" | "toolResult"
        ) {
            Some(MessageWireCodec::decode_raw(Arc::clone(&raw))?)
        } else {
            None
        };
        Ok(RawAgentMessageWire {
            raw,
            role,
            standard,
        })
    }
    pub(crate) fn encode_noop(
        w: &mut impl Write,
        m: &RawAgentMessageWire,
    ) -> Result<(), AgentMessageWireCodecError> {
        w.write_all(m.raw.get().as_bytes())?;
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deep_custom() {
        let mut b = br#"{"role":"plugin","content":"#.to_vec();
        b.extend(std::iter::repeat_n(b'[', 100_000));
        b.push(b'0');
        b.extend(std::iter::repeat_n(b']', 100_000));
        b.push(b'}');
        let d = AgentMessageWireCodec::decode(b).unwrap();
        assert!(d.standard.is_none());
        let mut o = vec![];
        AgentMessageWireCodec::encode_noop(&mut o, &d).unwrap();
        assert_eq!(o, d.raw.get().as_bytes());
    }
}
