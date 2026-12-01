use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::Arc;

use pi_plugin::{PluginContextError, ToolContext, ToolError};
use serde::Deserialize;
use serde_json::value::RawValue;

#[allow(dead_code)]
mod codec;
#[allow(dead_code)]
pub(crate) mod transaction;

use transaction::{CodemodeStore, StoreWrites, encode_logical};

pub(crate) const STORE_ENTRY_TYPE: &str = "codemode-store";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CustomEntryHead<'a> {
    #[serde(rename = "type", borrow)]
    entry_type: Option<Cow<'a, str>>,
    #[serde(borrow)]
    custom_type: Option<Cow<'a, str>>,
    #[serde(borrow)]
    data: Option<&'a RawValue>,
}

#[derive(Deserialize)]
struct StoreEntryData {
    set: BTreeMap<String, Arc<RawValue>>,
    delete: Vec<String>,
}

fn deserialize_raw<'a, T: Deserialize<'a>>(raw: &'a RawValue) -> Result<T, serde_json::Error> {
    let mut deserializer = serde_json::Deserializer::from_str(raw.get());
    deserializer.disable_recursion_limit();
    let value = T::deserialize(&mut deserializer)?;
    deserializer.end()?;
    Ok(value)
}

pub(crate) fn read(context: &ToolContext) -> Result<CodemodeStore, ToolError> {
    let snapshot = match context.session.snapshot() {
        Ok(snapshot) => snapshot,
        Err(PluginContextError::Unbound | PluginContextError::Unavailable(_)) => {
            return Ok(CodemodeStore::new());
        }
        Err(error) => return Err(error.into()),
    };
    let mut values = CodemodeStore::new();
    for entry in snapshot.branch() {
        let head: CustomEntryHead<'_> = deserialize_raw(entry.raw())
            .map_err(|error| ToolError::Execution(error.to_string()))?;
        if head.entry_type.as_deref() != Some("custom")
            || head.custom_type.as_deref() != Some(STORE_ENTRY_TYPE)
        {
            continue;
        }
        let Some(data) = head.data else {
            continue;
        };
        let Ok(data) = deserialize_raw::<StoreEntryData>(data) else {
            continue;
        };
        for key in data.delete {
            values.remove(&key);
        }
        values.extend(data.set);
    }
    Ok(values)
}

pub(crate) fn persist(context: &ToolContext, writes: StoreWrites) -> Result<(), ToolError> {
    if writes.is_empty() {
        return Ok(());
    }
    // The frozen prelude enforces JSON/key UTF-16 character limits at each
    // store() write. Reapplying a byte cap here rejects valid Unicode state and
    // incorrectly rejects historical snapshots that scripts only read/delete.
    let encoded =
        encode_logical(&writes).map_err(|error| ToolError::Execution(error.to_string()))?;
    let writes = pi_core::json::parse_raw_value(&encoded)
        .map_err(|error| ToolError::Execution(error.to_string()))?;
    match context.session.append_entry(STORE_ENTRY_TYPE, Some(writes)) {
        Ok(()) | Err(PluginContextError::Unbound | PluginContextError::Unavailable(_)) => Ok(()),
        Err(error) => Err(error.into()),
    }
}
