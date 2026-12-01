//! Raw JSON parsing.

mod error;
mod raw;

pub use error::{JsonError, JsonErrorKind, JsonSyntaxCode};
pub use raw::{JsonKind, parse_raw_value, raw_value_kind};
