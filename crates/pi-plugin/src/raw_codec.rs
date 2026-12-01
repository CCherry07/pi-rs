use std::sync::Arc;

use serde::de::DeserializeOwned;
use serde_json::value::RawValue;

pub(crate) fn document_eq(left: &Arc<RawValue>, right: &Arc<RawValue>) -> bool {
    left.get() == right.get()
}

pub(crate) fn root_string(document: &Arc<RawValue>) -> Result<String, serde_json::Error> {
    parse_scalar(document)
}

pub(crate) fn root_u64(document: &Arc<RawValue>) -> Result<u64, serde_json::Error> {
    parse_scalar(document)
}

fn parse_scalar<T: DeserializeOwned>(document: &RawValue) -> Result<T, serde_json::Error> {
    let mut deserializer = serde_json::Deserializer::from_str(document.get());
    deserializer.disable_recursion_limit();
    let value = T::deserialize(&mut deserializer)?;
    deserializer.end()?;
    Ok(value)
}
