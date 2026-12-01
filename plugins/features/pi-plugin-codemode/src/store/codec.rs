use std::fmt;
use std::sync::Arc;

use pi_core::json::parse_raw_value;
use serde::de::{IgnoredAny, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::value::RawValue;

use super::transaction::StoreError;

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct CurrentRecord {
    #[serde(rename = "format")]
    format: u64,
    pub transaction_id: String,
    pub index: u64,
    pub count: u64,
    pub encoding: String,
    pub payload: String,
    pub logical_bytes: u64,
    pub encoded_bytes: u64,
    pub commit: bool,
}

pub(super) fn record_format(document: &Arc<RawValue>) -> Result<Option<u64>, StoreError> {
    struct FormatVisitor;
    impl<'de> Visitor<'de> for FormatVisitor {
        type Value = Option<u64>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a JSON object")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut found = None;
            while let Some(name) = map.next_key::<String>()? {
                if name == "format" {
                    let raw = map.next_value::<Arc<RawValue>>()?;
                    if let Ok(format) = serde_json::from_str::<u64>(raw.get()) {
                        found = Some(format);
                    }
                } else {
                    map.next_value::<IgnoredAny>()?;
                }
            }
            Ok(found)
        }
    }

    let mut deserializer = serde_json::Deserializer::from_str(document.get());
    deserializer.disable_recursion_limit();
    match deserializer.deserialize_map(FormatVisitor) {
        Ok(value) => Ok(value),
        Err(error) if error.to_string().starts_with("invalid type") => Ok(None),
        Err(error) => Err(StoreError::new(error.to_string())),
    }
}

pub(super) fn decode_current_record(document: &Arc<RawValue>) -> Result<CurrentRecord, StoreError> {
    struct RecordVisitor;
    impl<'de> Visitor<'de> for RecordVisitor {
        type Value = CurrentRecord;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("an ordered codemode transaction record")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            fn next<'de, A, T>(map: &mut A, expected: &'static str) -> Result<T, A::Error>
            where
                A: MapAccess<'de>,
                T: Deserialize<'de>,
            {
                let Some(name) = map.next_key::<String>()? else {
                    return Err(serde::de::Error::custom(format!(
                        "current transaction record is missing {expected}"
                    )));
                };
                if name != expected {
                    return Err(serde::de::Error::custom(format!(
                        "current transaction field {name} is out of order"
                    )));
                }
                map.next_value()
            }

            let format = next(&mut map, "format")?;
            let transaction_id = next(&mut map, "transactionId")?;
            let index = next(&mut map, "index")?;
            let count = next(&mut map, "count")?;
            let encoding = next(&mut map, "encoding")?;
            let payload = next(&mut map, "payload")?;
            let logical_bytes = next(&mut map, "logicalBytes")?;
            let encoded_bytes = next(&mut map, "encodedBytes")?;
            let commit = next(&mut map, "commit")?;
            if map.next_key::<IgnoredAny>()?.is_some() {
                return Err(serde::de::Error::custom(
                    "current transaction record has unknown fields",
                ));
            }
            if format != 1 {
                return Err(serde::de::Error::custom(
                    "unsupported codemode transaction format",
                ));
            }
            Ok(CurrentRecord {
                format,
                transaction_id,
                index,
                count,
                encoding,
                payload,
                logical_bytes,
                encoded_bytes,
                commit,
            })
        }
    }

    let mut deserializer = serde_json::Deserializer::from_str(document.get());
    deserializer.disable_recursion_limit();
    let record = deserializer
        .deserialize_map(RecordVisitor)
        .map_err(|error| StoreError::new(error.to_string()))?;
    deserializer
        .end()
        .map_err(|error| StoreError::new(error.to_string()))?;
    Ok(record)
}

pub(super) fn encode_current_record(
    transaction_id: &str,
    index: u64,
    count: u64,
    payload: &str,
    logical_bytes: u64,
    encoded_bytes: u64,
    commit: bool,
) -> Result<Arc<RawValue>, StoreError> {
    let bytes = serde_json::to_vec(&CurrentRecord {
        format: 1,
        transaction_id: transaction_id.to_owned(),
        index,
        count,
        encoding: "base64".into(),
        payload: payload.into(),
        logical_bytes,
        encoded_bytes,
        commit,
    })
    .map_err(|error| StoreError::new(error.to_string()))?;
    parse_raw_value(&bytes).map_err(StoreError::from)
}
