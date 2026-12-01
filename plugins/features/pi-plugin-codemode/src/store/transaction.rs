use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{Display, Formatter};
use std::sync::Arc;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use pi_core::json::parse_raw_value;
use serde::Deserializer;
use serde::de::{MapAccess, SeqAccess, Visitor};
use serde_json::value::RawValue;

use super::codec::{CurrentRecord, decode_current_record, encode_current_record, record_format};

pub(crate) type CodemodeStore = BTreeMap<String, Arc<RawValue>>;

#[derive(Clone, Default)]
pub(crate) struct StoreWrites {
    set: BTreeMap<String, Arc<RawValue>>,
    delete: BTreeSet<String>,
}

impl StoreWrites {
    pub(crate) fn from_parts(
        set: BTreeMap<String, Arc<RawValue>>,
        mut delete: BTreeSet<String>,
    ) -> Self {
        delete.retain(|key| !set.contains_key(key));
        Self { set, delete }
    }

    pub(crate) fn set(&mut self, key: String, value: Arc<RawValue>) {
        self.delete.remove(&key);
        self.set.insert(key, value);
    }

    pub(crate) fn delete(&mut self, key: String) {
        self.set.remove(&key);
        self.delete.insert(key);
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.set.is_empty() && self.delete.is_empty()
    }

    fn apply(&self, store: &mut CodemodeStore) {
        for key in &self.delete {
            store.remove(key);
        }
        for (key, value) in &self.set {
            store.insert(key.clone(), value.clone());
        }
    }
}

#[derive(Debug)]
pub(crate) struct StoreError(String);

impl StoreError {
    pub(crate) fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl Display for StoreError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for StoreError {}

impl From<pi_core::json::JsonError> for StoreError {
    fn from(error: pi_core::json::JsonError) -> Self {
        Self(error.to_string())
    }
}

pub(crate) fn encode_transaction(
    transaction_id: &str,
    writes: &StoreWrites,
) -> Result<Vec<Arc<RawValue>>, StoreError> {
    let logical = encode_logical(writes)?;
    let logical_bytes = u64::try_from(logical.len())
        .map_err(|_| StoreError::new("codemode transaction logical length overflow"))?;
    let encoded = STANDARD.encode(logical);
    let encoded_bytes = u64::try_from(encoded.len())
        .map_err(|_| StoreError::new("codemode transaction encoded length overflow"))?;
    Ok(vec![encode_current_record(
        transaction_id,
        0,
        1,
        &encoded,
        logical_bytes,
        encoded_bytes,
        true,
    )?])
}

pub(crate) fn replay_transactions(branch: &[Arc<RawValue>]) -> Result<CodemodeStore, StoreError> {
    let mut completed = Vec::new();
    let mut pending: Option<PendingTransaction> = None;
    let mut committed = BTreeSet::new();

    for document in branch {
        if record_format(document)? != Some(1) {
            if pending.is_some() {
                return Err(StoreError::new(
                    "incomplete codemode transaction is not at the branch tip",
                ));
            }
            continue;
        }
        let record = decode_current_record(document)?;
        validate_record(&record)?;
        if committed.contains(&record.transaction_id) {
            return Err(StoreError::new(
                "codemode transaction has a post-commit record",
            ));
        }
        match pending.as_mut() {
            Some(transaction) => transaction.push(record)?,
            None => {
                if record.index != 0 {
                    return Err(StoreError::new(
                        "codemode transaction does not start at index zero",
                    ));
                }
                pending = Some(PendingTransaction::new(record)?);
            }
        }
        if pending.as_ref().is_some_and(PendingTransaction::complete) {
            let transaction = pending.take().expect("complete transaction exists");
            let transaction_id = transaction.transaction_id.clone();
            completed.push(transaction.finish()?);
            committed.insert(transaction_id);
        }
    }

    let mut store = CodemodeStore::new();
    for writes in completed {
        writes.apply(&mut store);
    }
    Ok(store)
}

struct PendingTransaction {
    transaction_id: String,
    count: u64,
    encoding: String,
    logical_bytes: u64,
    encoded_bytes: u64,
    next_index: u64,
    payload: String,
    committed: bool,
}

impl PendingTransaction {
    fn new(record: CurrentRecord) -> Result<Self, StoreError> {
        if record.count == 0 {
            return Err(StoreError::new(
                "codemode transaction count must be positive",
            ));
        }
        if record.commit != (record.count == 1) {
            return Err(StoreError::new(
                "codemode transaction commit must be on the final index",
            ));
        }
        let payload_bytes = u64::try_from(record.payload.len())
            .map_err(|_| StoreError::new("codemode transaction encoded length overflow"))?;
        if payload_bytes > record.encoded_bytes {
            return Err(StoreError::new(
                "codemode transaction payload exceeds encoded length",
            ));
        }
        Ok(Self {
            transaction_id: record.transaction_id,
            count: record.count,
            encoding: record.encoding,
            logical_bytes: record.logical_bytes,
            encoded_bytes: record.encoded_bytes,
            next_index: 1,
            payload: record.payload,
            committed: record.commit,
        })
    }

    fn push(&mut self, record: CurrentRecord) -> Result<(), StoreError> {
        if record.transaction_id != self.transaction_id
            || record.count != self.count
            || record.encoding != self.encoding
            || record.logical_bytes != self.logical_bytes
            || record.encoded_bytes != self.encoded_bytes
        {
            return Err(StoreError::new(
                "codemode transaction metadata changed between records",
            ));
        }
        if record.index != self.next_index {
            return Err(StoreError::new(
                "codemode transaction indexes are not contiguous",
            ));
        }
        if record.commit != (record.index + 1 == record.count) {
            return Err(StoreError::new(
                "codemode transaction commit must be on the final index",
            ));
        }
        let payload_bytes = u64::try_from(self.payload.len())
            .map_err(|_| StoreError::new("codemode transaction encoded length overflow"))?
            .checked_add(
                u64::try_from(record.payload.len())
                    .map_err(|_| StoreError::new("codemode transaction encoded length overflow"))?,
            )
            .ok_or_else(|| StoreError::new("codemode transaction encoded length overflow"))?;
        if payload_bytes > self.encoded_bytes {
            return Err(StoreError::new(
                "codemode transaction payload exceeds encoded length",
            ));
        }
        self.payload.push_str(&record.payload);
        self.next_index += 1;
        self.committed = record.commit;
        Ok(())
    }

    fn complete(&self) -> bool {
        self.committed
    }

    fn finish(self) -> Result<StoreWrites, StoreError> {
        if self.encoding != "base64" {
            return Err(StoreError::new(
                "codemode transaction encoding must be base64",
            ));
        }
        if self.next_index != self.count {
            return Err(StoreError::new(
                "codemode transaction is missing one or more records",
            ));
        }
        if u64::try_from(self.payload.len()).ok() != Some(self.encoded_bytes) {
            return Err(StoreError::new(
                "codemode transaction encoded length does not match",
            ));
        }
        let logical = STANDARD
            .decode(self.payload)
            .map_err(|_| StoreError::new("codemode transaction payload is not valid base64"))?;
        if u64::try_from(logical.len()).ok() != Some(self.logical_bytes) {
            return Err(StoreError::new(
                "codemode transaction logical length does not match",
            ));
        }
        decode_logical(logical)
    }
}

fn validate_record(record: &CurrentRecord) -> Result<(), StoreError> {
    let payload_bytes = u64::try_from(record.payload.len())
        .map_err(|_| StoreError::new("codemode transaction payload chunk is invalid"))?;
    if payload_bytes == 0 || payload_bytes % 4 != 0 {
        return Err(StoreError::new(
            "codemode transaction payload chunk is invalid",
        ));
    }
    if record.encoding != "base64" {
        return Err(StoreError::new(
            "codemode transaction encoding must be base64",
        ));
    }
    STANDARD
        .decode(&record.payload)
        .map_err(|_| StoreError::new("codemode transaction payload is not valid base64"))?;
    if !record.commit && record.payload.contains('=') {
        return Err(StoreError::new(
            "codemode transaction non-final payload contains base64 padding",
        ));
    }
    if record.index >= record.count || record.logical_bytes < 22 {
        return Err(StoreError::new(
            "codemode transaction metadata is out of range",
        ));
    }
    let encoded_bytes = record
        .logical_bytes
        .checked_add(2)
        .and_then(|length| length.checked_div(3))
        .and_then(|quartets| quartets.checked_mul(4))
        .ok_or_else(|| StoreError::new("codemode transaction encoded length overflow"))?;
    if record.encoded_bytes != encoded_bytes {
        return Err(StoreError::new(
            "codemode transaction encoded length does not match logical length",
        ));
    }
    let minimum_payload_bytes = record
        .count
        .checked_mul(4)
        .ok_or_else(|| StoreError::new("codemode transaction payload minimum overflow"))?;
    if minimum_payload_bytes > record.encoded_bytes {
        return Err(StoreError::new(
            "codemode transaction record count exceeds encoded payload quartets",
        ));
    }
    Ok(())
}

pub(crate) fn encode_logical(writes: &StoreWrites) -> Result<Vec<u8>, StoreError> {
    let mut bytes = br#"{"set":{"#.to_vec();
    for (index, (key, value)) in writes.set.iter().enumerate() {
        if index > 0 {
            bytes.push(b',');
        }
        bytes.extend(serde_json::to_vec(key).map_err(|error| StoreError::new(error.to_string()))?);
        bytes.push(b':');
        bytes.extend(value.get().as_bytes());
    }
    bytes.extend(br#"},"delete":["#);
    for (index, key) in writes.delete.iter().enumerate() {
        if index > 0 {
            bytes.push(b',');
        }
        bytes.extend(serde_json::to_vec(key).map_err(|error| StoreError::new(error.to_string()))?);
    }
    bytes.extend(b"]}");
    Ok(bytes)
}

fn decode_logical(bytes: Vec<u8>) -> Result<StoreWrites, StoreError> {
    struct SetVisitor;
    impl<'de> Visitor<'de> for SetVisitor {
        type Value = BTreeMap<String, Arc<RawValue>>;
        fn expecting(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("the codemode transaction set object")
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut set = BTreeMap::new();
            while let Some((key, value)) = map.next_entry::<String, Arc<RawValue>>()? {
                if set.insert(key, value).is_some() {
                    return Err(serde::de::Error::custom(
                        "codemode transaction set contains a duplicate key",
                    ));
                }
            }
            Ok(set)
        }
    }
    struct DeleteVisitor;
    impl<'de> Visitor<'de> for DeleteVisitor {
        type Value = BTreeSet<String>;
        fn expecting(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("the codemode transaction delete array")
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            let mut delete = BTreeSet::new();
            while let Some(key) = seq.next_element::<String>()? {
                if !delete.insert(key) {
                    return Err(serde::de::Error::custom(
                        "codemode transaction delete contains a duplicate key",
                    ));
                }
            }
            Ok(delete)
        }
    }
    struct LogicalVisitor;
    impl<'de> Visitor<'de> for LogicalVisitor {
        type Value = StoreWrites;
        fn expecting(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("codemode transaction writes")
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            if map.next_key::<String>()?.as_deref() != Some("set") {
                return Err(serde::de::Error::custom(
                    "codemode transaction writes are missing set",
                ));
            }
            let set = map.next_value_seed(SetSeed)?;
            if map.next_key::<String>()?.as_deref() != Some("delete") {
                return Err(serde::de::Error::custom(
                    "codemode transaction writes are missing delete",
                ));
            }
            let delete = map.next_value_seed(DeleteSeed)?;
            if map.next_key::<serde::de::IgnoredAny>()?.is_some() {
                return Err(serde::de::Error::custom(
                    "codemode transaction writes must contain set then delete",
                ));
            }
            Ok(StoreWrites::from_parts(set, delete))
        }
    }
    struct SetSeed;
    impl<'de> serde::de::DeserializeSeed<'de> for SetSeed {
        type Value = BTreeMap<String, Arc<RawValue>>;
        fn deserialize<D: serde::Deserializer<'de>>(
            self,
            deserializer: D,
        ) -> Result<Self::Value, D::Error> {
            deserializer.deserialize_map(SetVisitor)
        }
    }
    struct DeleteSeed;
    impl<'de> serde::de::DeserializeSeed<'de> for DeleteSeed {
        type Value = BTreeSet<String>;
        fn deserialize<D: serde::Deserializer<'de>>(
            self,
            deserializer: D,
        ) -> Result<Self::Value, D::Error> {
            deserializer.deserialize_seq(DeleteVisitor)
        }
    }

    let raw = parse_raw_value(&bytes)?;
    let mut deserializer = serde_json::Deserializer::from_str(raw.get());
    deserializer.disable_recursion_limit();
    let writes = deserializer
        .deserialize_map(LogicalVisitor)
        .map_err(|error| StoreError::new(error.to_string()))?;
    deserializer
        .end()
        .map_err(|error| StoreError::new(error.to_string()))?;
    Ok(writes)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use base64::Engine;
    use pi_core::json::parse_raw_value;
    use serde_json::value::RawValue;

    use super::{CodemodeStore, STANDARD, StoreWrites, encode_transaction, replay_transactions};

    fn document(raw: impl Into<Vec<u8>>) -> Arc<RawValue> {
        parse_raw_value(&raw.into()).unwrap()
    }

    fn writes(set: &[(&str, &str)], deleted: &[&str]) -> StoreWrites {
        StoreWrites::from_parts(
            set.iter()
                .map(|(key, value)| ((*key).to_owned(), document(value.as_bytes().to_vec())))
                .collect(),
            deleted.iter().map(|key| (*key).to_owned()).collect(),
        )
    }

    #[test]
    fn current_writes_keep_one_record_transaction_shape() {
        let records = encode_transaction("tx", &writes(&[("a", "1")], &[])).unwrap();

        assert_eq!(records.len(), 1);
        assert_eq!(
            records[0].get().as_bytes(),
            br#"{"format":1,"transactionId":"tx","index":0,"count":1,"encoding":"base64","payload":"eyJzZXQiOnsiYSI6MX0sImRlbGV0ZSI6W119","logicalBytes":27,"encodedBytes":36,"commit":true}"#
        );
    }

    #[test]
    fn current_replay_rejects_malformed_base64_and_length_mismatch() {
        let valid = encode_transaction("bad", &writes(&[("a", "1")], &[])).unwrap();
        let raw = valid[0].get();

        let malformed = vec![document(raw.replace("eyJz", "!!!!"))];
        assert!(replay_transactions(&malformed).is_err());

        let wrong_logical = vec![document(
            raw.replace("\"logicalBytes\":27", "\"logicalBytes\":28"),
        )];
        assert!(replay_transactions(&wrong_logical).is_err());

        let wrong_encoded = vec![document(
            raw.replace("\"encodedBytes\":36", "\"encodedBytes\":40"),
        )];
        assert!(replay_transactions(&wrong_encoded).is_err());

        let out_of_order = vec![document(raw.replace(
            "\"format\":1,\"transactionId\":\"bad\"",
            "\"transactionId\":\"bad\",\"format\":1",
        ))];
        assert!(replay_transactions(&out_of_order).is_err());
    }

    #[test]
    fn selected_branch_replay_applies_only_current_committed_transactions() {
        let left = encode_transaction("left", &writes(&[("left", "1")], &[])).unwrap();
        let right = encode_transaction("right", &writes(&[("right", "2")], &[])).unwrap();
        let ignored = document(br#"{"set":{"old":true},"delete":[]}"#.to_vec());

        let mut selected = vec![ignored];
        selected.extend(left);
        let left_store = replay_transactions(&selected).unwrap();
        assert_eq!(
            left_store.keys().map(String::as_str).collect::<Vec<_>>(),
            ["left"]
        );

        selected.extend(right);
        let right_store = replay_transactions(&selected).unwrap();
        assert_eq!(
            right_store.keys().map(String::as_str).collect::<Vec<_>>(),
            ["left", "right"]
        );
    }

    #[test]
    fn delete_then_set_keeps_the_final_set() {
        let writes = writes(&[("same", "42")], &["same"]);
        let records = encode_transaction("normalize", &writes).unwrap();
        let record = crate::store::codec::decode_current_record(&records[0]).unwrap();
        let payload = STANDARD.decode(record.payload).unwrap();
        assert_eq!(payload, br#"{"set":{"same":42},"delete":[]}"#);

        let store: CodemodeStore = replay_transactions(&records).unwrap();
        assert_eq!(store["same"].get().as_bytes(), b"42");
    }
}
