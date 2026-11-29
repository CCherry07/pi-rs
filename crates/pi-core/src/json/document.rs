use std::fmt::{Debug, Formatter};
use std::ops::Range;
use std::sync::Arc;

use super::backend;
use super::{JsonBudget, JsonError, JsonErrorKind};

/// Shared flat JSON bytes.
#[derive(Clone)]
pub struct JsonBuffer(Arc<[u8]>);

impl JsonBuffer {
    /// Retains owned bytes in one shared flat allocation.
    pub fn from_vec(bytes: Vec<u8>) -> Self {
        Self(Arc::from(bytes))
    }

    pub(crate) fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    pub(crate) fn shares_storage_with(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Debug for JsonBuffer {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_tuple("JsonBuffer")
            .field(&format_args!("{} bytes", self.0.len()))
            .finish()
    }
}

/// Type of one validated JSON value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JsonKind {
    /// JSON `null`.
    Null,
    /// JSON boolean.
    Bool,
    /// JSON number.
    Number,
    /// JSON string.
    String,
    /// JSON array.
    Array,
    /// JSON object.
    Object,
}

/// One complete validated JSON document backed by shared flat bytes.
#[derive(Clone)]
pub struct JsonDocument {
    source: JsonBuffer,
    document_range: Range<usize>,
    value_range: Range<usize>,
    root_kind: JsonKind,
}

impl JsonDocument {
    /// Validates and retains an owned complete JSON document.
    pub fn parse_owned(bytes: Vec<u8>, budget: &mut JsonBudget) -> Result<Self, JsonError> {
        let input_len = u64::try_from(bytes.len())
            .expect("JSON input length must fit u64 on supported targets");
        budget.admit_input(input_len)?;
        let source = JsonBuffer::from_vec(bytes);
        let document_range = 0..source.as_bytes().len();
        Self::parse_admitted_range(source, document_range, budget)
    }

    /// Validates owned bytes already admitted by the same operation budget.
    ///
    /// JSONL owners use this after the physical-line reader has charged the
    /// source bytes. Validation still charges deterministic parse work and
    /// observes the same inherited deadline without double-charging input.
    pub fn parse_pre_admitted_owned(
        bytes: Vec<u8>,
        budget: &mut JsonBudget,
    ) -> Result<Self, JsonError> {
        let source = JsonBuffer::from_vec(bytes);
        let document_range = 0..source.as_bytes().len();
        Self::parse_admitted_range(source, document_range, budget)
    }

    /// Validates one complete JSON document in an existing shared source range.
    pub fn parse_shared_range(
        source: JsonBuffer,
        range: Range<usize>,
        budget: &mut JsonBudget,
    ) -> Result<Self, JsonError> {
        if range.start > range.end || range.end > source.as_bytes().len() {
            return Err(JsonError::new(JsonErrorKind::InvalidRange, None));
        }
        let length = range
            .end
            .checked_sub(range.start)
            .ok_or_else(|| JsonError::new(JsonErrorKind::InvalidRange, None))?;
        let input_len =
            u64::try_from(length).expect("JSON input length must fit u64 on supported targets");
        budget.admit_input(input_len)?;
        Self::parse_admitted_range(source, range, budget)
    }

    fn parse_admitted_range(
        source: JsonBuffer,
        document_range: Range<usize>,
        budget: &mut JsonBudget,
    ) -> Result<Self, JsonError> {
        let bytes = &source.as_bytes()[document_range.clone()];
        let validated = backend::validate(bytes, budget)?;
        let value_start = document_range
            .start
            .checked_add(validated.value_range.start)
            .ok_or_else(|| JsonError::new(JsonErrorKind::InvalidRange, None))?;
        let value_end = document_range
            .start
            .checked_add(validated.value_range.end)
            .ok_or_else(|| JsonError::new(JsonErrorKind::InvalidRange, None))?;
        Ok(Self {
            source,
            document_range,
            value_range: value_start..value_end,
            root_kind: validated.root_kind,
        })
    }

    /// Returns the exact supplied document range, including leading and trailing whitespace.
    pub fn as_document_bytes(&self) -> &[u8] {
        &self.source.as_bytes()[self.document_range.clone()]
    }

    /// Returns the exact root value range without surrounding document whitespace.
    pub fn as_value_bytes(&self) -> &[u8] {
        &self.source.as_bytes()[self.value_range.clone()]
    }

    /// Returns the physical document byte length, including surrounding whitespace.
    pub fn byte_len(&self) -> usize {
        self.document_range.len()
    }

    /// Returns the root JSON kind.
    pub fn root_kind(&self) -> JsonKind {
        self.root_kind
    }

    /// Returns whether two documents retain the same flat source allocation.
    pub fn shares_source_with(&self, other: &Self) -> bool {
        self.source.shares_storage_with(&other.source)
    }

    /// Copies this physical document into an independent flat allocation.
    ///
    /// Callers own the retention-ratio decision; this operation only enforces the selected
    /// operation budget and preserves the exact document and root-value ranges.
    pub fn detached_copy(&self, budget: &mut JsonBudget) -> Result<Self, JsonError> {
        let length = u64::try_from(self.document_range.len())
            .expect("JSON document length must fit u64 on supported targets");
        budget.admit_output(length)?;
        budget.charge_work(1)?;
        budget.checkpoint()?;
        let mut detached = Vec::with_capacity(self.document_range.len());
        for chunk in self.as_document_bytes().chunks(4 * 1024) {
            budget
                .charge_work(u64::try_from(chunk.len()).expect("JSON copy chunk must fit u64"))?;
            budget.checkpoint()?;
            detached.extend_from_slice(chunk);
        }

        let value_start = self
            .value_range
            .start
            .checked_sub(self.document_range.start)
            .ok_or_else(|| JsonError::new(JsonErrorKind::InvalidRange, None))?;
        let value_end = self
            .value_range
            .end
            .checked_sub(self.document_range.start)
            .ok_or_else(|| JsonError::new(JsonErrorKind::InvalidRange, None))?;
        let source = JsonBuffer::from_vec(detached);
        Ok(Self::from_validated_parts(
            source,
            0..self.document_range.len(),
            value_start..value_end,
            self.root_kind,
        ))
    }

    /// Compares the exact root value bytes.
    pub fn wire_eq(&self, other: &Self) -> bool {
        self.as_value_bytes() == other.as_value_bytes()
    }

    pub(crate) fn source(&self) -> &JsonBuffer {
        &self.source
    }

    pub(crate) fn source_bytes(&self) -> &[u8] {
        self.source.as_bytes()
    }

    pub(crate) fn document_range(&self) -> Range<usize> {
        self.document_range.clone()
    }

    pub(crate) fn value_range(&self) -> Range<usize> {
        self.value_range.clone()
    }

    pub(crate) fn from_validated_parts(
        source: JsonBuffer,
        document_range: Range<usize>,
        value_range: Range<usize>,
        root_kind: JsonKind,
    ) -> Self {
        Self {
            source,
            document_range,
            value_range,
            root_kind,
        }
    }
}

impl Debug for JsonDocument {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        let mut digest = 0xcbf2_9ce4_8422_2325_u64;
        for byte in self.as_value_bytes() {
            digest ^= u64::from(*byte);
            digest = digest.wrapping_mul(0x0000_0100_0000_01b3);
        }
        formatter
            .debug_struct("JsonDocument")
            .field("root_kind", &self.root_kind)
            .field("document_bytes", &self.document_range.len())
            .field("value_bytes", &self.value_range.len())
            .field("digest", &format_args!("{digest:016x}"))
            .finish()
    }
}
