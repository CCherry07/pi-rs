use std::fmt::{Display, Formatter};
use std::sync::Arc;

use pi_core::json::parse_raw_value;
use serde::Serialize;
use serde_json::value::RawValue;

use crate::store::transaction::StoreWrites;

#[derive(Clone)]
pub(crate) struct RawCall {
    pub id: u32,
    pub name: String,
    pub arguments: Arc<RawValue>,
}

#[derive(Clone)]
pub(crate) struct RawReply {
    pub id: u32,
    pub value: Option<Arc<RawValue>>,
}

#[derive(Clone, Copy)]
pub(crate) struct RawBridge;

impl RawBridge {
    pub(crate) const fn current() -> Self {
        Self
    }

    pub(crate) fn capture_value(self, raw: &str) -> Result<Arc<RawValue>, RawBridgeError> {
        self.parse(raw.as_bytes())
    }

    pub(crate) fn capture_store_value(self, raw: &str) -> Result<Arc<RawValue>, RawBridgeError> {
        self.parse(raw.as_bytes())
    }

    pub(crate) fn capture_call(
        self,
        id: u32,
        name: impl Into<String>,
        raw_arguments: Option<&str>,
    ) -> Result<RawCall, RawBridgeError> {
        Ok(RawCall {
            id,
            name: name.into(),
            arguments: self.capture_value(raw_arguments.unwrap_or("null"))?,
        })
    }

    pub(crate) fn capture_reply(
        self,
        id: u32,
        raw_value: Option<&str>,
    ) -> Result<RawReply, RawBridgeError> {
        Ok(RawReply {
            id,
            value: raw_value.map(|raw| self.capture_value(raw)).transpose()?,
        })
    }

    pub(crate) fn capture_store_writes(self, raw: &str) -> Result<StoreWrites, RawBridgeError> {
        self.capture_value(raw)?;
        let entries: Vec<Vec<String>> =
            serde_json::from_str(raw).map_err(|error| RawBridgeError::new(error.to_string()))?;
        let mut writes = StoreWrites::default();
        for entry in entries {
            match entry.as_slice() {
                [key] => writes.delete(key.clone()),
                [key, value] => writes.set(key.clone(), self.capture_store_value(value)?),
                _ => return Err(RawBridgeError::new("Invalid store writes")),
            }
        }
        Ok(writes)
    }

    pub(crate) fn build_single_input_frame(
        self,
        call: &RawCall,
        context: &Arc<RawValue>,
    ) -> Result<Arc<RawValue>, RawBridgeError> {
        #[derive(Serialize)]
        struct Frame<'a> {
            id: u32,
            name: &'a str,
            arguments: &'a RawValue,
            context: &'a RawValue,
        }
        self.serialize(&Frame {
            id: call.id,
            name: &call.name,
            arguments: &call.arguments,
            context,
        })
    }

    pub(crate) fn build_result_hook_frame(
        self,
        call: &RawCall,
        reply: &RawReply,
    ) -> Result<Arc<RawValue>, RawBridgeError> {
        if reply.id != call.id {
            return Err(RawBridgeError::new("raw reply id does not match call id"));
        }
        #[derive(Serialize)]
        struct Frame<'a> {
            id: u32,
            name: &'a str,
            arguments: &'a RawValue,
            result: Option<&'a RawValue>,
        }
        self.serialize(&Frame {
            id: call.id,
            name: &call.name,
            arguments: &call.arguments,
            result: reply.value.as_deref(),
        })
    }

    fn parse(self, bytes: &[u8]) -> Result<Arc<RawValue>, RawBridgeError> {
        Ok(parse_raw_value(bytes)?)
    }

    fn serialize<T: Serialize>(self, value: &T) -> Result<Arc<RawValue>, RawBridgeError> {
        let bytes =
            serde_json::to_vec(value).map_err(|error| RawBridgeError::new(error.to_string()))?;
        Ok(parse_raw_value(&bytes)?)
    }
}

#[derive(Debug)]
pub(crate) struct RawBridgeError(String);

impl RawBridgeError {
    fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl Display for RawBridgeError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for RawBridgeError {}

impl From<pi_core::json::JsonError> for RawBridgeError {
    fn from(error: pi_core::json::JsonError) -> Self {
        Self(error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::RawBridge;

    #[test]
    fn raw_values_deeper_than_513_levels_cross_the_private_bridge() {
        let bridge = RawBridge::current();
        let depth = 1024;
        let mut raw = String::with_capacity(depth * 2 + 1);
        raw.extend(std::iter::repeat_n('[', depth));
        raw.push('0');
        raw.extend(std::iter::repeat_n(']', depth));

        let call = bridge.capture_call(1, "deep", Some(&raw)).unwrap();
        let reply = bridge.capture_reply(1, Some(&raw)).unwrap();
        let store = bridge.capture_store_value(&raw).unwrap();
        assert_eq!(call.arguments.get(), raw);
        assert_eq!(reply.value.unwrap().get(), raw);
        assert_eq!(store.get(), raw);
    }

    #[test]
    fn pending_store_writes_keep_map_last_write_wins() {
        let bridge = RawBridge::current();
        let writes = bridge
            .capture_store_writes(r#"[["a","1"],["a"],["a","2"],["b","3"],["b"]]"#)
            .unwrap();
        let records = crate::store::transaction::encode_transaction("writes", &writes).unwrap();
        let store = crate::store::transaction::replay_transactions(&records).unwrap();
        assert_eq!(store.keys().map(String::as_str).collect::<Vec<_>>(), ["a"]);
        assert_eq!(store["a"].get(), "2");
    }
}
