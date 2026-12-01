use crate::json::{JsonError, parse_raw_value};
use serde::Deserialize;
use serde_json::value::RawValue;
use std::io::Write;
use std::sync::Arc;

#[derive(Debug, thiserror::Error)]
pub(crate) enum MessageWireCodecError {
    #[error(transparent)]
    Json(#[from] JsonError),
    #[error("invalid message wire envelope: {0}")]
    Shape(&'static str),
    #[error(transparent)]
    Serde(#[from] serde_json::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}
#[derive(Clone, Debug)]
pub(crate) struct RawMessageWire {
    pub(crate) raw: Arc<RawValue>,
    pub(crate) role: String,
    pub(crate) timestamp_ms: i64,
    pub(crate) content: Option<Arc<RawValue>>,
    pub(crate) custom_type: Option<String>,
    pub(crate) display: bool,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Head {
    role: String,
    #[serde(rename = "timestamp")]
    timestamp_ms: i64,
    #[serde(
        default,
        deserialize_with = "crate::session::strict_optional::deserialize"
    )]
    content: Option<Arc<RawValue>>,
    custom_type: Option<String>,
    #[serde(default)]
    display: bool,
}
pub(crate) struct MessageWireCodec;
impl MessageWireCodec {
    pub(crate) fn decode(bytes: Vec<u8>) -> Result<RawMessageWire, MessageWireCodecError> {
        Self::decode_raw(parse_raw_value(&bytes)?)
    }
    pub(crate) fn decode_raw(raw: Arc<RawValue>) -> Result<RawMessageWire, MessageWireCodecError> {
        let mut de = serde_json::Deserializer::from_str(raw.get());
        de.disable_recursion_limit();
        let h = Head::deserialize(&mut de)?;
        de.end()?;
        if !matches!(
            h.role.as_str(),
            "system" | "user" | "assistant" | "toolResult" | "custom"
        ) {
            return Err(MessageWireCodecError::Shape("unsupported standard role"));
        }
        let (custom_type, display) = if h.role == "custom" {
            if let Some(c) = &h.content
                && !matches!(kind(c), b'"' | b'[')
            {
                return Err(MessageWireCodecError::Shape("invalid custom content"));
            }
            (
                Some(
                    h.custom_type
                        .ok_or(MessageWireCodecError::Shape("missing customType"))?,
                ),
                h.display,
            )
        } else {
            if h.content.is_none() {
                return Err(MessageWireCodecError::Shape("missing content"));
            }
            (None, false)
        };
        Ok(RawMessageWire {
            raw,
            role: h.role,
            timestamp_ms: h.timestamp_ms,
            content: h.content,
            custom_type,
            display,
        })
    }
    pub(crate) fn encode_noop(
        w: &mut impl Write,
        m: &RawMessageWire,
    ) -> Result<(), MessageWireCodecError> {
        w.write_all(m.raw.get().as_bytes())?;
        Ok(())
    }
}
fn kind(r: &RawValue) -> u8 {
    r.get()
        .bytes()
        .find(|b| !b.is_ascii_whitespace())
        .unwrap_or_default()
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_extensions() {
        let d = MessageWireCodec::decode(
            br#" {"role":"user","content":"hi","timestamp":7,"x":1,"x":2} "#.to_vec(),
        )
        .unwrap();
        assert_eq!(d.role, "user");
        assert_eq!(d.timestamp_ms, 7);
        let mut o = vec![];
        MessageWireCodec::encode_noop(&mut o, &d).unwrap();
        assert_eq!(o, d.raw.get().as_bytes());
    }
    #[test]
    fn validates_custom() {
        assert!(
            MessageWireCodec::decode(
                br#"{"role":"custom","customType":"x","timestamp":1}"#.to_vec(),
            )
            .is_ok()
        );
        for b in [
            br#"{"role":"custom","timestamp":1}"#.as_slice(),
            br#"{"role":"custom","customType":"x","content":null,"timestamp":1}"#.as_slice(),
        ] {
            assert!(MessageWireCodec::decode(b.to_vec()).is_err())
        }
    }
}
