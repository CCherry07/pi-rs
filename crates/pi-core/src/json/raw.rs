use std::sync::Arc;

use serde::Deserialize;
use serde_json::error::Category;
use serde_json::value::RawValue;

use super::{JsonError, JsonErrorKind, JsonSyntaxCode};

/// The JSON kind at the root of a validated raw value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JsonKind {
    Null,
    Bool,
    Number,
    String,
    Array,
    Object,
}

/// Returns the root kind of a validated raw value.
pub fn raw_value_kind(value: &RawValue) -> JsonKind {
    match value.get().as_bytes().first() {
        Some(b'{') => JsonKind::Object,
        Some(b'[') => JsonKind::Array,
        Some(b'"') => JsonKind::String,
        Some(b't' | b'f') => JsonKind::Bool,
        Some(b'n') => JsonKind::Null,
        Some(_) => JsonKind::Number,
        None => unreachable!("RawValue cannot be empty"),
    }
}

pub fn parse_raw_value(input: &[u8]) -> Result<Arc<RawValue>, JsonError> {
    if let Err(error) = std::str::from_utf8(input) {
        return Err(JsonError::new(
            JsonErrorKind::InvalidUtf8,
            u64::try_from(error.valid_up_to()).ok(),
        ));
    }
    let mut deserializer = serde_json::Deserializer::from_slice(input);
    deserializer.disable_recursion_limit();
    let raw = Arc::<RawValue>::deserialize(&mut deserializer).map_err(map_error)?;
    deserializer
        .end()
        .map_err(|_| JsonError::new(JsonErrorKind::Syntax(JsonSyntaxCode::TrailingData), None))?;
    Ok(raw)
}

fn map_error(error: serde_json::Error) -> JsonError {
    let code = match error.classify() {
        Category::Eof => JsonSyntaxCode::UnexpectedEof,
        Category::Io | Category::Syntax | Category::Data => JsonSyntaxCode::UnexpectedToken,
    };
    JsonError::new(JsonErrorKind::Syntax(code), None)
}
