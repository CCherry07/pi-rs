use std::sync::Arc;

use serde::Serialize;
use serde_json::value::RawValue;

pub(crate) fn document<T>(value: &T) -> Result<Arc<RawValue>, String>
where
    T: ?Sized + Serialize,
{
    serde_json::value::to_raw_value(value)
        .map(Arc::from)
        .map_err(|error| error.to_string())
}
