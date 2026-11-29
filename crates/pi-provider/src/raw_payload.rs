//! Private Stage 2 provider payload ownership and construction.
//!
//! Production provider traits and transports deliberately remain on their
//! existing DOM path until the Task 11 compatibility atom.

use std::time::{Duration, Instant};

use pi_core::json::{JsonBudget, JsonDocument, JsonError, JsonKind, JsonPolicy, JsonWriter};

pub(crate) const MIB: u64 = 1024 * 1024;

static PROVIDER_ITEM: JsonPolicy =
    JsonPolicy::new("provider.raw.item", 128 * MIB, 0, Duration::from_secs(30));
static PROVIDER_AGGREGATE: JsonPolicy = JsonPolicy::new(
    "provider.raw.aggregate",
    512 * MIB,
    512 * MIB,
    Duration::from_secs(60),
);

#[derive(Clone, Copy)]
pub(crate) struct RawProviderPolicies {
    item: &'static JsonPolicy,
    aggregate: &'static JsonPolicy,
}

impl RawProviderPolicies {
    pub(crate) const fn injected(
        item: &'static JsonPolicy,
        aggregate: &'static JsonPolicy,
    ) -> Self {
        Self { item, aggregate }
    }

    const fn standard() -> Self {
        Self::injected(&PROVIDER_ITEM, &PROVIDER_AGGREGATE)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RawProviderLimits {
    pub(crate) item_bytes: u64,
    pub(crate) aggregate_bytes: u64,
    pub(crate) item_elapsed: Duration,
    pub(crate) aggregate_elapsed: Duration,
}

/// Provider-specific envelope validation has completed for this document.
#[derive(Clone, Debug)]
pub(crate) struct ProviderPayload(JsonDocument);

impl ProviderPayload {
    pub(crate) fn as_bytes(&self) -> &[u8] {
        self.0.as_document_bytes()
    }

    pub(crate) fn document(&self) -> &JsonDocument {
        &self.0
    }
}

#[derive(Clone, Copy)]
pub(crate) enum ProviderField<'a> {
    String(&'static str, &'a str),
    Bool(&'static str, bool),
    Number(&'static str, &'a str),
    Raw(&'static str, &'a JsonDocument),
    Null(&'static str),
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum RawProviderError {
    #[error(transparent)]
    Json(#[from] JsonError),
    #[error("provider payload root must be an object, got {actual:?}")]
    InvalidPayloadRoot { actual: JsonKind },
    #[error("provider item is {actual} bytes; item limit is {limit}")]
    ItemLimit { actual: u64, limit: u64 },
    #[error("{operation} size overflow")]
    SizeOverflow { operation: &'static str },
    #[error("provider aggregate operation cannot continue after a failed terminal write")]
    OperationConsumed,
    #[error("{operation} is {actual} bytes; aggregate limit is {limit}")]
    AggregateLimit {
        operation: &'static str,
        actual: u64,
        limit: u64,
    },
}

#[derive(Clone, Copy)]
pub(crate) struct RawProviderCodec {
    policies: RawProviderPolicies,
    inherited_deadline: Option<Instant>,
}

impl RawProviderCodec {
    pub(crate) const fn standard() -> Self {
        Self {
            policies: RawProviderPolicies::standard(),
            inherited_deadline: None,
        }
    }

    pub(crate) const fn with_policies(policies: RawProviderPolicies) -> Self {
        Self {
            policies,
            inherited_deadline: None,
        }
    }

    pub(crate) const fn with_inherited_deadline(
        mut self,
        inherited_deadline: Option<Instant>,
    ) -> Self {
        self.inherited_deadline = inherited_deadline;
        self
    }

    pub(crate) const fn limits(&self) -> RawProviderLimits {
        RawProviderLimits {
            item_bytes: self.policies.item.max_input_bytes,
            aggregate_bytes: self.policies.aggregate.max_output_bytes,
            item_elapsed: self.policies.item.max_elapsed,
            aggregate_elapsed: self.policies.aggregate.max_elapsed,
        }
    }

    /// Starts one provider-owned operation. Every admitted leaf shares the
    /// item work/deadline allowance and every whole-envelope replacement
    /// shares the aggregate allowance selected at this boundary.
    pub(crate) fn start_operation(&self) -> Result<RawProviderOperation, RawProviderError> {
        Ok(RawProviderOperation {
            item_policy: self.policies.item,
            aggregate_item_bytes: self.policies.aggregate.max_input_bytes,
            aggregate_output_bytes: self.policies.aggregate.max_output_bytes,
            item_budget: JsonBudget::start(self.policies.item, self.inherited_deadline)?,
            aggregate_budget: Some(JsonBudget::start(
                self.policies.aggregate,
                self.inherited_deadline,
            )?),
            admitted_item_bytes: 0,
        })
    }

    /// Admits one open-ended leaf before it can join a provider aggregate.
    pub(crate) fn parse_item(&self, bytes: Vec<u8>) -> Result<JsonDocument, RawProviderError> {
        self.start_operation()?.parse_item(bytes)
    }

    /// Admits a complete provider envelope without changing any supplied byte.
    pub(crate) fn admit_payload(
        &self,
        bytes: Vec<u8>,
    ) -> Result<ProviderPayload, RawProviderError> {
        self.start_operation()?.admit_payload(bytes)
    }

    pub(crate) fn build_array(
        &self,
        items: &[&JsonDocument],
    ) -> Result<JsonDocument, RawProviderError> {
        self.start_operation()?.build_array(items)
    }

    pub(crate) fn build_payload(
        &self,
        fields: &[ProviderField<'_>],
    ) -> Result<ProviderPayload, RawProviderError> {
        self.start_operation()?.build_payload(fields)
    }

    pub(crate) fn checked_aggregate_bytes(
        &self,
        operation: &'static str,
        parts: impl IntoIterator<Item = u64>,
    ) -> Result<u64, RawProviderError> {
        checked_bytes(self.policies.aggregate.max_output_bytes, operation, parts)
    }
}

pub(crate) struct RawProviderOperation {
    item_policy: &'static JsonPolicy,
    aggregate_item_bytes: u64,
    aggregate_output_bytes: u64,
    item_budget: JsonBudget,
    aggregate_budget: Option<JsonBudget>,
    admitted_item_bytes: u64,
}

impl RawProviderOperation {
    pub(crate) fn parse_item(&mut self, bytes: Vec<u8>) -> Result<JsonDocument, RawProviderError> {
        let length = u64::try_from(bytes.len()).map_err(|_| RawProviderError::SizeOverflow {
            operation: "provider item",
        })?;
        if length > self.item_policy.max_input_bytes {
            return Err(RawProviderError::ItemLimit {
                actual: length,
                limit: self.item_policy.max_input_bytes,
            });
        }
        let next =
            self.admitted_item_bytes
                .checked_add(length)
                .ok_or(RawProviderError::SizeOverflow {
                    operation: "provider items",
                })?;
        let aggregate_limit = self.aggregate_item_bytes;
        if next > aggregate_limit {
            return Err(RawProviderError::AggregateLimit {
                operation: "provider items",
                actual: next,
                limit: aggregate_limit,
            });
        }
        self.admitted_item_bytes = next;
        Ok(JsonDocument::parse_pre_admitted_owned(
            bytes,
            &mut self.item_budget,
        )?)
    }

    pub(crate) fn admit_payload(
        &mut self,
        bytes: Vec<u8>,
    ) -> Result<ProviderPayload, RawProviderError> {
        let budget = self
            .aggregate_budget
            .as_mut()
            .ok_or(RawProviderError::OperationConsumed)?;
        payload(JsonDocument::parse_owned(bytes, budget)?)
    }

    pub(crate) fn apply_hook<F>(
        &mut self,
        current: &ProviderPayload,
        hook: F,
    ) -> Result<ProviderPayload, RawProviderError>
    where
        F: FnOnce(&[u8]) -> Result<Vec<u8>, RawProviderError>,
    {
        self.admit_payload(hook(current.as_bytes())?)
    }

    pub(crate) fn build_array(
        &mut self,
        items: &[&JsonDocument],
    ) -> Result<JsonDocument, RawProviderError> {
        checked_bytes(
            self.aggregate_output_bytes,
            "provider array",
            items.iter().map(|item| value_len(item)),
        )?;
        let budget = self
            .aggregate_budget
            .take()
            .ok_or(RawProviderError::OperationConsumed)?;
        let mut writer = JsonWriter::new(budget);
        writer.begin_array()?;
        for item in items {
            writer.raw_value(item.root())?;
        }
        writer.end_array()?;
        let (document, budget) = writer.finish_with_budget()?;
        self.aggregate_budget = Some(budget);
        Ok(document)
    }

    pub(crate) fn build_payload(
        &mut self,
        fields: &[ProviderField<'_>],
    ) -> Result<ProviderPayload, RawProviderError> {
        checked_bytes(
            self.aggregate_output_bytes,
            "provider payload",
            fields.iter().flat_map(field_minimum_lengths),
        )?;
        let budget = self
            .aggregate_budget
            .take()
            .ok_or(RawProviderError::OperationConsumed)?;
        let mut writer = JsonWriter::new(budget);
        writer.begin_object()?;
        write_fields(&mut writer, fields)?;
        writer.end_object()?;
        let (document, budget) = writer.finish_with_budget()?;
        self.aggregate_budget = Some(budget);
        payload(document)
    }
}

fn write_fields(
    writer: &mut JsonWriter,
    fields: &[ProviderField<'_>],
) -> Result<(), RawProviderError> {
    for field in fields {
        match field {
            ProviderField::String(name, value) => {
                writer.member_name(name)?;
                writer.string(value)?;
            }
            ProviderField::Bool(name, value) => {
                writer.member_name(name)?;
                writer.bool(*value)?;
            }
            ProviderField::Number(name, value) => {
                writer.member_name(name)?;
                writer.number_lexeme(value)?;
            }
            ProviderField::Raw(name, value) => {
                writer.member_name(name)?;
                writer.raw_value(value.root())?;
            }
            ProviderField::Null(name) => {
                writer.member_name(name)?;
                writer.null()?;
            }
        }
    }
    Ok(())
}

fn checked_bytes(
    limit: u64,
    operation: &'static str,
    parts: impl IntoIterator<Item = u64>,
) -> Result<u64, RawProviderError> {
    let mut total = 0_u64;
    for part in parts {
        total = total
            .checked_add(part)
            .ok_or(RawProviderError::SizeOverflow { operation })?;
    }
    if total > limit {
        return Err(RawProviderError::AggregateLimit {
            operation,
            actual: total,
            limit,
        });
    }
    Ok(total)
}

fn payload(document: JsonDocument) -> Result<ProviderPayload, RawProviderError> {
    if document.root_kind() != JsonKind::Object {
        return Err(RawProviderError::InvalidPayloadRoot {
            actual: document.root_kind(),
        });
    }
    Ok(ProviderPayload(document))
}

fn value_len(document: &JsonDocument) -> u64 {
    u64::try_from(document.as_value_bytes().len())
        .expect("JSON document length must fit u64 on supported targets")
}

fn field_minimum_lengths(field: &ProviderField<'_>) -> [u64; 2] {
    let (name, value_length) = match field {
        ProviderField::String(name, value) | ProviderField::Number(name, value) => (
            *name,
            u64::try_from(value.len()).expect("provider string length fits u64"),
        ),
        ProviderField::Bool(name, _) => (*name, 5),
        ProviderField::Raw(name, value) => (*name, value_len(value)),
        ProviderField::Null(name) => (*name, 4),
    };
    [
        u64::try_from(name.len()).expect("provider field name length fits u64"),
        value_length,
    ]
}
