mod struson;

use std::ops::Range;

use super::{JsonBudget, JsonError, JsonKind};

pub(crate) struct ValidatedDocument {
    pub(crate) value_range: Range<usize>,
    pub(crate) root_kind: JsonKind,
}

pub(crate) fn validate(
    bytes: &[u8],
    budget: &mut JsonBudget,
) -> Result<ValidatedDocument, JsonError> {
    struson::validate(bytes, budget)
}
