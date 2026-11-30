use std::fmt::{Display, Formatter};
use std::time::Duration;

use pi_core::json::{JsonBudget, JsonDocument, JsonPolicy, JsonWriter};
use serde_json::{Map, Value};

use crate::store::transaction::{CodemodeStore, StoreWrites};

const MIB: u64 = 1024 * 1024;

static VALUE: JsonPolicy = JsonPolicy::new(
    "codemode raw bridge value",
    512 * MIB,
    512 * MIB,
    Duration::from_secs(10),
);
static STORE_VALUE: JsonPolicy = JsonPolicy::new(
    "codemode raw bridge stored value",
    786_432,
    786_432,
    Duration::from_secs(10),
);
static SINGLE_INPUT_FRAME: JsonPolicy = JsonPolicy::new(
    "codemode raw bridge single-input frame",
    528 * MIB,
    528 * MIB,
    Duration::from_secs(10),
);
static RESULT_HOOK_FRAME: JsonPolicy = JsonPolicy::new(
    "codemode raw bridge result-hook frame",
    1_040 * MIB,
    1_040 * MIB,
    Duration::from_secs(10),
);

#[derive(Clone, Copy)]
pub(crate) struct RawBridgePolicies {
    value: &'static JsonPolicy,
    store_value: &'static JsonPolicy,
    single_input_frame: &'static JsonPolicy,
    result_hook_frame: &'static JsonPolicy,
}

impl RawBridgePolicies {
    const CURRENT: Self = Self {
        value: &VALUE,
        store_value: &STORE_VALUE,
        single_input_frame: &SINGLE_INPUT_FRAME,
        result_hook_frame: &RESULT_HOOK_FRAME,
    };

    #[cfg(test)]
    pub(crate) const fn injected(
        value: &'static JsonPolicy,
        store_value: &'static JsonPolicy,
        single_input_frame: &'static JsonPolicy,
        result_hook_frame: &'static JsonPolicy,
    ) -> Self {
        Self {
            value,
            store_value,
            single_input_frame,
            result_hook_frame,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RawBridgeLimits {
    pub value_bytes: u64,
    pub single_input_frame_bytes: u64,
    pub result_hook_frame_bytes: u64,
}

#[derive(Clone)]
pub(crate) struct RawCall {
    pub id: u32,
    pub name: String,
    pub arguments: JsonDocument,
}

#[derive(Clone)]
pub(crate) struct RawReply {
    pub id: u32,
    pub value: Option<JsonDocument>,
}

#[derive(Clone, Copy)]
pub(crate) struct RawBridge {
    policies: RawBridgePolicies,
}

impl RawBridge {
    pub(crate) const fn current() -> Self {
        Self {
            policies: RawBridgePolicies::CURRENT,
        }
    }

    #[cfg(test)]
    pub(crate) const fn with_policies(policies: RawBridgePolicies) -> Self {
        Self { policies }
    }

    pub(crate) fn limits(self) -> RawBridgeLimits {
        RawBridgeLimits {
            value_bytes: self.policies.value.max_input_bytes,
            single_input_frame_bytes: self.policies.single_input_frame.max_output_bytes,
            result_hook_frame_bytes: self.policies.result_hook_frame.max_output_bytes,
        }
    }

    pub(crate) fn capture_value(self, raw: &str) -> Result<JsonDocument, RawBridgeError> {
        self.parse(raw.as_bytes().to_vec(), self.policies.value)
    }

    pub(crate) fn capture_store_value(self, raw: &str) -> Result<JsonDocument, RawBridgeError> {
        self.parse(raw.as_bytes().to_vec(), self.policies.store_value)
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

    pub(crate) fn capture_compat_store(
        self,
        values: &Map<String, Value>,
    ) -> Result<CodemodeStore, RawBridgeError> {
        values
            .iter()
            .map(|(key, value)| {
                let mut writer =
                    JsonWriter::new(JsonBudget::start(self.policies.store_value, None)?);
                writer.serde_value(value)?;
                Ok((key.clone(), writer.finish()?))
            })
            .collect()
    }

    pub(crate) fn build_single_input_frame(
        self,
        call: &RawCall,
        context: &JsonDocument,
    ) -> Result<JsonDocument, RawBridgeError> {
        let mut writer =
            JsonWriter::new(JsonBudget::start(self.policies.single_input_frame, None)?);
        writer.begin_object()?;
        writer.member_name("id")?;
        writer.number_lexeme(&call.id.to_string())?;
        writer.member_name("name")?;
        writer.string(&call.name)?;
        writer.member_name("arguments")?;
        writer.raw_value(call.arguments.root())?;
        writer.member_name("context")?;
        writer.raw_value(context.root())?;
        writer.end_object()?;
        Ok(writer.finish()?)
    }

    pub(crate) fn build_result_hook_frame(
        self,
        call: &RawCall,
        reply: &RawReply,
    ) -> Result<JsonDocument, RawBridgeError> {
        if reply.id != call.id {
            return Err(RawBridgeError::new("raw reply id does not match call id"));
        }
        let mut writer = JsonWriter::new(JsonBudget::start(self.policies.result_hook_frame, None)?);
        writer.begin_object()?;
        writer.member_name("id")?;
        writer.number_lexeme(&call.id.to_string())?;
        writer.member_name("name")?;
        writer.string(&call.name)?;
        writer.member_name("arguments")?;
        writer.raw_value(call.arguments.root())?;
        writer.member_name("result")?;
        match &reply.value {
            Some(value) => writer.raw_value(value.root())?,
            None => writer.null()?,
        }
        writer.end_object()?;
        Ok(writer.finish()?)
    }

    fn parse(
        self,
        bytes: Vec<u8>,
        policy: &'static JsonPolicy,
    ) -> Result<JsonDocument, RawBridgeError> {
        Ok(JsonDocument::parse_owned(
            bytes,
            &mut JsonBudget::start(policy, None)?,
        )?)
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
    use std::time::Duration;

    use pi_core::json::JsonPolicy;

    use super::{RawBridge, RawBridgePolicies};

    #[test]
    fn codemode_raw_frame_policies_account_for_complete_outer_frames() {
        let production = RawBridge::current().limits();
        assert_eq!(production.value_bytes, 512 * 1024 * 1024);
        assert_eq!(production.single_input_frame_bytes, 528 * 1024 * 1024);
        assert_eq!(production.result_hook_frame_bytes, 1_040 * 1024 * 1024);

        static VALUE: JsonPolicy =
            JsonPolicy::new("raw bridge reduced value", 256, 256, Duration::from_secs(5));
        static STORE: JsonPolicy =
            JsonPolicy::new("raw bridge reduced store", 256, 256, Duration::from_secs(5));
        static FRAME: JsonPolicy =
            JsonPolicy::new("raw bridge reduced frame", 512, 512, Duration::from_secs(5));
        let bridge =
            RawBridge::with_policies(RawBridgePolicies::injected(&VALUE, &STORE, &FRAME, &FRAME));
        let call = bridge
            .capture_call(7, "nested", Some(r#"{"x":1}"#))
            .unwrap();
        let context = bridge.capture_value(r#"{"cwd":"/tmp"}"#).unwrap();
        let result_value = format!(r#"{{"content":["{}"]}}"#, "x".repeat(64));
        let result = bridge.capture_reply(7, Some(&result_value)).unwrap();
        let single = bridge.build_single_input_frame(&call, &context).unwrap();
        let result_hook = bridge.build_result_hook_frame(&call, &result).unwrap();
        assert!(result_hook.as_document_bytes().len() > single.as_document_bytes().len());

        let single_limit = Box::leak(Box::new(JsonPolicy::new(
            "raw bridge exact single",
            single.as_document_bytes().len() as u64 - 1,
            single.as_document_bytes().len() as u64 - 1,
            Duration::from_secs(5),
        )));
        let result_limit = Box::leak(Box::new(JsonPolicy::new(
            "raw bridge exact result",
            result_hook.as_document_bytes().len() as u64 - 1,
            result_hook.as_document_bytes().len() as u64 - 1,
            Duration::from_secs(5),
        )));
        let constrained = RawBridge::with_policies(RawBridgePolicies::injected(
            &VALUE,
            &STORE,
            single_limit,
            result_limit,
        ));
        assert!(
            constrained
                .build_single_input_frame(&call, &context)
                .is_err()
        );
        assert!(constrained.build_result_hook_frame(&call, &result).is_err());
    }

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
        assert_eq!(call.arguments.as_value_bytes(), raw.as_bytes());
        assert_eq!(reply.value.unwrap().as_value_bytes(), raw.as_bytes());
        assert_eq!(store.as_value_bytes(), raw.as_bytes());
    }

    #[test]
    fn pending_store_writes_keep_map_last_write_wins() {
        let bridge = RawBridge::current();
        let writes = bridge
            .capture_store_writes(r#"[["a","1"],["a"],["a","2"],["b","3"],["b"]]"#)
            .unwrap();
        let policy = crate::store::transaction::TransactionPolicy::injected(1024, 128, 256, 1024);
        let records =
            crate::store::transaction::encode_transaction("writes", &writes, policy).unwrap();
        let store = crate::store::transaction::replay_transactions(&records, policy).unwrap();
        assert_eq!(store.keys().map(String::as_str).collect::<Vec<_>>(), ["a"]);
        assert_eq!(store["a"].as_value_bytes(), b"2");
    }
}
