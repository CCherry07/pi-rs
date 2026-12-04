//! Shared recursion-limit-disabled RawValue JSON helpers.

use std::sync::Arc;

use serde::{Serialize, de::DeserializeOwned};
use serde_json::value::RawValue;

pub(crate) fn parse_raw_json<T: DeserializeOwned>(raw: &RawValue) -> Result<T, String> {
    let mut deserializer = serde_json::Deserializer::from_str(raw.get());
    deserializer.disable_recursion_limit();
    let value = T::deserialize(&mut deserializer).map_err(|error| error.to_string())?;
    deserializer.end().map_err(|error| error.to_string())?;
    Ok(value)
}

pub(crate) fn encode_raw_json<T: Serialize>(value: &T) -> Result<Arc<RawValue>, String> {
    serde_json::value::to_raw_value(value)
        .map(Arc::from)
        .map_err(|error| error.to_string())
}
