//! JSON foundations for raw wire documents and temporary bounded compatibility helpers.
//!
//! Arbitrary JSON is retained as validated flat bytes through [`JsonDocument`]. Existing
//! `*_with_max_depth` helpers remain available for callers which have not yet migrated.

mod backend;
mod budget;
mod compat;
mod document;
mod error;

pub use budget::{JsonBudget, JsonPolicy};
pub use compat::{
    clone_with_max_depth, from_slice_with_max_depth, from_str_with_max_depth,
    semantically_equal_with_max_depth, to_string_with_max_depth, to_value_with_max_depth,
    to_vec_with_max_depth,
};
pub use document::{JsonBuffer, JsonDocument, JsonKind};
pub use error::{JsonError, JsonErrorKind, JsonSyntaxCode};
