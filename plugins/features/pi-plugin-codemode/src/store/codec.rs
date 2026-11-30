use std::time::Duration;

use pi_core::json::{JsonBudget, JsonDocument, JsonKind, JsonPolicy};

use super::transaction::StoreError;

static RECORD_DOCUMENT: JsonPolicy = JsonPolicy::new(
    "codemode current transaction record",
    704 * 1024 * 1024,
    704 * 1024 * 1024,
    Duration::from_secs(10),
);

#[derive(Debug)]
pub(super) struct CurrentRecord {
    pub transaction_id: String,
    pub index: u64,
    pub count: u64,
    pub encoding: String,
    pub payload: String,
    pub logical_bytes: u64,
    pub encoded_bytes: u64,
    pub commit: bool,
}

pub(super) fn record_format(document: &JsonDocument) -> Result<Option<u64>, StoreError> {
    if document.root_kind() != JsonKind::Object {
        return Ok(None);
    }
    let mut budget = JsonBudget::start(&RECORD_DOCUMENT, None)?;
    let mut fields = document.object(&mut budget)?;
    let mut found = None;
    while let Some((name, value)) = fields.next_decoded_member()? {
        if name != "format" || value.kind() != JsonKind::Number {
            continue;
        }
        let format = value.as_u64()?;
        if format == 1 {
            return Ok(Some(1));
        }
        found = Some(format);
    }
    Ok(found)
}

pub(super) fn decode_current_record(document: &JsonDocument) -> Result<CurrentRecord, StoreError> {
    let mut budget = JsonBudget::start(&RECORD_DOCUMENT, None)?;
    let mut fields = document.object(&mut budget)?;
    let expected = [
        "format",
        "transactionId",
        "index",
        "count",
        "encoding",
        "payload",
        "logicalBytes",
        "encodedBytes",
        "commit",
    ];
    let mut values = Vec::with_capacity(expected.len());
    for expected_name in expected {
        let Some((name, value)) = fields.next_decoded_member()? else {
            return Err(StoreError::new(format!(
                "current transaction record is missing {expected_name}"
            )));
        };
        if name != expected_name {
            return Err(StoreError::new(format!(
                "current transaction field {name} is out of order"
            )));
        }
        values.push(value);
    }
    if fields.next_member()?.is_some() {
        return Err(StoreError::new(
            "current transaction record has unknown fields",
        ));
    }
    if values[0].as_u64()? != 1 {
        return Err(StoreError::new("unsupported codemode transaction format"));
    }
    drop(fields);
    let mut string_budget = JsonBudget::start(&RECORD_DOCUMENT, None)?;
    Ok(CurrentRecord {
        transaction_id: values[1].as_str(&mut string_budget)?.into_owned(),
        index: values[2].as_u64()?,
        count: values[3].as_u64()?,
        encoding: values[4].as_str(&mut string_budget)?.into_owned(),
        payload: values[5].as_str(&mut string_budget)?.into_owned(),
        logical_bytes: values[6].as_u64()?,
        encoded_bytes: values[7].as_u64()?,
        commit: values[8].as_bool()?,
    })
}

pub(super) fn encode_current_record(
    transaction_id: &str,
    index: u64,
    count: u64,
    payload: &str,
    logical_bytes: u64,
    encoded_bytes: u64,
    commit: bool,
) -> Result<JsonDocument, StoreError> {
    let transaction_id = serde_json::to_string(transaction_id)
        .map_err(|error| StoreError::new(error.to_string()))?;
    let payload =
        serde_json::to_string(payload).map_err(|error| StoreError::new(error.to_string()))?;
    let bytes = format!(
        "{{\"format\":1,\"transactionId\":{transaction_id},\"index\":{index},\"count\":{count},\"encoding\":\"base64\",\"payload\":{payload},\"logicalBytes\":{logical_bytes},\"encodedBytes\":{encoded_bytes},\"commit\":{commit}}}"
    )
    .into_bytes();
    Ok(JsonDocument::parse_owned(
        bytes,
        &mut JsonBudget::start(&RECORD_DOCUMENT, None)?,
    )?)
}
