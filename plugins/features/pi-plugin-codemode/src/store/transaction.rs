use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{Display, Formatter};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use pi_core::json::{JsonBudget, JsonDocument, JsonKind, JsonPolicy};

use super::codec::{CurrentRecord, decode_current_record, encode_current_record, record_format};

const MIB: u64 = 1024 * 1024;

static LOGICAL_DOCUMENT: JsonPolicy = JsonPolicy::new(
    "codemode current transaction logical payload",
    512 * MIB,
    512 * MIB,
    Duration::from_secs(10),
);

pub(crate) type CodemodeStore = BTreeMap<String, JsonDocument>;

#[derive(Clone, Default)]
pub(crate) struct StoreWrites {
    set: BTreeMap<String, JsonDocument>,
    delete: BTreeSet<String>,
}

impl StoreWrites {
    pub(crate) fn from_parts(
        set: BTreeMap<String, JsonDocument>,
        mut delete: BTreeSet<String>,
    ) -> Self {
        delete.retain(|key| !set.contains_key(key));
        Self { set, delete }
    }

    pub(crate) fn set(&mut self, key: String, value: JsonDocument) {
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

#[derive(Clone, Copy, Debug)]
pub(crate) struct TransactionPolicy {
    pub max_logical_bytes: u64,
    pub max_payload_bytes: u64,
    pub max_record_bytes: u64,
    pub max_batch_bytes: u64,
}

impl TransactionPolicy {
    pub(crate) const CURRENT: Self = Self {
        max_logical_bytes: 512 * MIB,
        max_payload_bytes: 127 * MIB,
        max_record_bytes: 128 * MIB,
        max_batch_bytes: 704 * MIB,
    };

    #[cfg(test)]
    pub(crate) const fn injected(
        max_logical_bytes: u64,
        max_payload_bytes: u64,
        max_record_bytes: u64,
        max_batch_bytes: u64,
    ) -> Self {
        Self {
            max_logical_bytes,
            max_payload_bytes,
            max_record_bytes,
            max_batch_bytes,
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
    policy: TransactionPolicy,
) -> Result<Vec<JsonDocument>, StoreError> {
    let logical = encode_logical(writes)?;
    let logical_bytes = u64::try_from(logical.len())
        .map_err(|_| StoreError::new("codemode transaction logical length overflow"))?;
    if logical_bytes > policy.max_logical_bytes {
        return Err(StoreError::new(
            "codemode transaction logical payload is too large",
        ));
    }
    let encoded = STANDARD.encode(logical);
    let encoded_bytes = u64::try_from(encoded.len())
        .map_err(|_| StoreError::new("codemode transaction encoded length overflow"))?;
    let chunk_bytes = select_chunk_bytes(
        transaction_id,
        encoded.len(),
        logical_bytes,
        encoded_bytes,
        policy,
    )?;
    let count = encoded.len().div_ceil(chunk_bytes);
    let count_u64 = u64::try_from(count)
        .map_err(|_| StoreError::new("codemode transaction record count overflow"))?;
    let mut records = Vec::with_capacity(count);
    let mut batch_bytes = 0_u64;
    for (index, payload) in encoded.as_bytes().chunks(chunk_bytes).enumerate() {
        let payload = std::str::from_utf8(payload)
            .map_err(|_| StoreError::new("base64 encoder returned invalid UTF-8"))?;
        let record = encode_current_record(
            transaction_id,
            u64::try_from(index)
                .map_err(|_| StoreError::new("codemode transaction index overflow"))?,
            count_u64,
            payload,
            logical_bytes,
            encoded_bytes,
            index + 1 == count,
        )?;
        let record_bytes = u64::try_from(record.as_document_bytes().len())
            .map_err(|_| StoreError::new("codemode transaction record length overflow"))?;
        if record_bytes > policy.max_record_bytes {
            return Err(StoreError::new("codemode transaction record is too large"));
        }
        batch_bytes = batch_bytes
            .checked_add(record_bytes)
            .ok_or_else(|| StoreError::new("codemode transaction batch length overflow"))?;
        if batch_bytes > policy.max_batch_bytes {
            return Err(StoreError::new("codemode transaction batch is too large"));
        }
        records.push(record);
    }
    Ok(records)
}

pub(crate) fn replay_transactions(
    branch: &[JsonDocument],
    policy: TransactionPolicy,
) -> Result<CodemodeStore, StoreError> {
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
        validate_record_limits(document, &record, policy)?;
        if committed.contains(&record.transaction_id) {
            return Err(StoreError::new(
                "codemode transaction has a post-commit record",
            ));
        }
        match pending.as_mut() {
            Some(transaction) => transaction.push(document, record, policy)?,
            None => {
                if record.index != 0 {
                    return Err(StoreError::new(
                        "codemode transaction does not start at index zero",
                    ));
                }
                pending = Some(PendingTransaction::new(document, record)?);
            }
        }
        if pending.as_ref().is_some_and(PendingTransaction::complete) {
            let transaction = pending.take().expect("complete transaction exists");
            let transaction_id = transaction.transaction_id.clone();
            completed.push(transaction.finish(policy)?);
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
    batch_bytes: u64,
    payload: String,
    committed: bool,
}

impl PendingTransaction {
    fn new(document: &JsonDocument, record: CurrentRecord) -> Result<Self, StoreError> {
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
            batch_bytes: u64::try_from(document.as_document_bytes().len())
                .map_err(|_| StoreError::new("codemode transaction record length overflow"))?,
            payload: record.payload,
            committed: record.commit,
        })
    }

    fn push(
        &mut self,
        document: &JsonDocument,
        record: CurrentRecord,
        policy: TransactionPolicy,
    ) -> Result<(), StoreError> {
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
        self.batch_bytes = self
            .batch_bytes
            .checked_add(
                u64::try_from(document.as_document_bytes().len())
                    .map_err(|_| StoreError::new("codemode transaction record length overflow"))?,
            )
            .ok_or_else(|| StoreError::new("codemode transaction batch length overflow"))?;
        if self.batch_bytes > policy.max_batch_bytes {
            return Err(StoreError::new("codemode transaction batch is too large"));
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

    fn finish(self, policy: TransactionPolicy) -> Result<StoreWrites, StoreError> {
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
        if self.logical_bytes > policy.max_logical_bytes {
            return Err(StoreError::new(
                "codemode transaction logical payload is too large",
            ));
        }
        decode_logical(logical)
    }
}

fn validate_record_limits(
    document: &JsonDocument,
    record: &CurrentRecord,
    policy: TransactionPolicy,
) -> Result<(), StoreError> {
    if u64::try_from(document.as_document_bytes().len())
        .ok()
        .is_none_or(|length| length > policy.max_record_bytes)
    {
        return Err(StoreError::new("codemode transaction record is too large"));
    }
    let payload_bytes = u64::try_from(record.payload.len())
        .map_err(|_| StoreError::new("codemode transaction payload chunk is invalid"))?;
    if payload_bytes == 0 || payload_bytes > policy.max_payload_bytes || payload_bytes % 4 != 0 {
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
    if record.index >= record.count
        || record.logical_bytes < 22
        || record.logical_bytes > policy.max_logical_bytes
    {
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
    let payload_capacity = record
        .count
        .checked_mul(policy.max_payload_bytes)
        .ok_or_else(|| StoreError::new("codemode transaction payload capacity overflow"))?;
    if payload_capacity < record.encoded_bytes {
        return Err(StoreError::new(
            "codemode transaction record count cannot contain encoded payload",
        ));
    }
    Ok(())
}

fn select_chunk_bytes(
    transaction_id: &str,
    encoded_len: usize,
    logical_bytes: u64,
    encoded_bytes: u64,
    policy: TransactionPolicy,
) -> Result<usize, StoreError> {
    let mut chunk_bytes = usize::try_from(policy.max_payload_bytes)
        .unwrap_or(usize::MAX)
        .min(encoded_len);
    chunk_bytes -= chunk_bytes % 4;
    if chunk_bytes == 0 {
        return Err(StoreError::new(
            "codemode transaction payload limit is smaller than one base64 quartet",
        ));
    }
    loop {
        let count = encoded_len.div_ceil(chunk_bytes);
        let probe_payload = "A".repeat(chunk_bytes.min(encoded_len));
        let probe = encode_current_record(
            transaction_id,
            u64::try_from(count - 1)
                .map_err(|_| StoreError::new("codemode transaction index overflow"))?,
            u64::try_from(count)
                .map_err(|_| StoreError::new("codemode transaction count overflow"))?,
            &probe_payload,
            logical_bytes,
            encoded_bytes,
            count == 1,
        )?;
        let record_bytes = u64::try_from(probe.as_document_bytes().len())
            .map_err(|_| StoreError::new("codemode transaction record length overflow"))?;
        if record_bytes <= policy.max_record_bytes {
            return Ok(chunk_bytes);
        }
        let excess = record_bytes - policy.max_record_bytes;
        let reduction = usize::try_from(excess)
            .unwrap_or(usize::MAX)
            .saturating_add(3)
            / 4
            * 4;
        chunk_bytes = chunk_bytes.saturating_sub(reduction);
        chunk_bytes -= chunk_bytes % 4;
        if chunk_bytes == 0 {
            return Err(StoreError::new(
                "codemode transaction metadata exceeds the record limit",
            ));
        }
    }
}

fn encode_logical(writes: &StoreWrites) -> Result<Vec<u8>, StoreError> {
    let mut bytes = br#"{"set":{"#.to_vec();
    for (index, (key, value)) in writes.set.iter().enumerate() {
        if index > 0 {
            bytes.push(b',');
        }
        bytes.extend(serde_json::to_vec(key).map_err(|error| StoreError::new(error.to_string()))?);
        bytes.push(b':');
        bytes.extend(value.as_value_bytes());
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
    let document =
        JsonDocument::parse_owned(bytes, &mut JsonBudget::start(&LOGICAL_DOCUMENT, None)?)?;
    let mut budget = JsonBudget::start(&LOGICAL_DOCUMENT, None)?;
    let mut fields = document.object(&mut budget)?;
    let Some((set_name, set_value)) = fields.next_decoded_member()? else {
        return Err(StoreError::new(
            "codemode transaction writes are missing set",
        ));
    };
    let Some((delete_name, delete_value)) = fields.next_decoded_member()? else {
        return Err(StoreError::new(
            "codemode transaction writes are missing delete",
        ));
    };
    if set_name != "set" || delete_name != "delete" || fields.next_member()?.is_some() {
        return Err(StoreError::new(
            "codemode transaction writes must contain set then delete",
        ));
    }
    if set_value.kind() != JsonKind::Object || delete_value.kind() != JsonKind::Array {
        return Err(StoreError::new(
            "codemode transaction writes have invalid collection types",
        ));
    }

    let set_document = set_value.share();
    let delete_document = delete_value.share();
    drop(fields);
    let mut set_budget = JsonBudget::start(&LOGICAL_DOCUMENT, None)?;
    let mut set_fields = set_document.object(&mut set_budget)?;
    let mut set = BTreeMap::new();
    while let Some((key, value)) = set_fields.next_decoded_member()? {
        if set.insert(key, value.share()).is_some() {
            return Err(StoreError::new(
                "codemode transaction set contains a duplicate key",
            ));
        }
    }
    let mut delete_budget = JsonBudget::start(&LOGICAL_DOCUMENT, None)?;
    let mut delete_values = delete_document.array(&mut delete_budget)?;
    let mut delete = BTreeSet::new();
    while let Some(value) = delete_values.next_element()? {
        let mut string_budget = JsonBudget::start(&LOGICAL_DOCUMENT, None)?;
        let key = value.as_str(&mut string_budget)?.into_owned();
        if !delete.insert(key) {
            return Err(StoreError::new(
                "codemode transaction delete contains a duplicate key",
            ));
        }
    }
    Ok(StoreWrites::from_parts(set, delete))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use base64::Engine;
    use pi_core::json::{JsonBudget, JsonDocument, JsonPolicy};

    use crate::store::codec::CurrentRecord;

    use super::{
        CodemodeStore, STANDARD, StoreWrites, TransactionPolicy, encode_transaction,
        replay_transactions,
    };

    static DOCUMENT: JsonPolicy = JsonPolicy::new(
        "codemode transaction test document",
        16 * 1024,
        0,
        Duration::from_secs(5),
    );

    fn document(raw: impl Into<Vec<u8>>) -> JsonDocument {
        JsonDocument::parse_owned(raw.into(), &mut JsonBudget::start(&DOCUMENT, None).unwrap())
            .unwrap()
    }

    fn writes(set: &[(&str, &str)], deleted: &[&str]) -> StoreWrites {
        StoreWrites::from_parts(
            set.iter()
                .map(|(key, value)| ((*key).to_owned(), document(value.as_bytes().to_vec())))
                .collect(),
            deleted.iter().map(|key| (*key).to_owned()).collect(),
        )
    }

    fn reduced_policy() -> TransactionPolicy {
        TransactionPolicy::injected(1024, 40, 192, 4096)
    }

    #[test]
    fn current_writes_keep_one_record_transaction_shape() {
        let records = encode_transaction(
            "tx",
            &writes(&[("a", "1")], &[]),
            TransactionPolicy::injected(1024, 128, 256, 1024),
        )
        .unwrap();

        assert_eq!(records.len(), 1);
        assert_eq!(
            records[0].as_value_bytes(),
            br#"{"format":1,"transactionId":"tx","index":0,"count":1,"encoding":"base64","payload":"eyJzZXQiOnsiYSI6MX0sImRlbGV0ZSI6W119","logicalBytes":27,"encodedBytes":36,"commit":true}"#
        );
    }

    #[test]
    fn current_chunks_respect_logical_record_and_batch_limits() {
        let policy = reduced_policy();
        let records = encode_transaction(
            "chunked",
            &writes(&[("value", &format!("\"{}\"", "x".repeat(96)))], &[]),
            policy,
        )
        .unwrap();

        assert!(records.len() > 1);
        let total = records
            .iter()
            .map(|record| record.as_document_bytes().len() as u64)
            .sum::<u64>();
        assert!(total <= policy.max_batch_bytes);
        for record in &records {
            assert!(record.as_document_bytes().len() as u64 <= policy.max_record_bytes);
            let payload = crate::store::codec::decode_current_record(record)
                .unwrap()
                .payload;
            assert!(payload.len() as u64 <= policy.max_payload_bytes);
            assert_eq!(payload.len() % 4, 0);
        }

        let first = crate::store::codec::decode_current_record(&records[0]).unwrap();
        let optimistic = crate::store::codec::encode_current_record(
            "chunked",
            first.count - 1,
            first.count,
            &"A".repeat(40),
            first.logical_bytes,
            first.encoded_bytes,
            true,
        )
        .unwrap();
        let exact_policy = TransactionPolicy::injected(
            1024,
            40,
            optimistic.as_document_bytes().len() as u64,
            4096,
        );
        assert!(
            encode_transaction(
                "chunked",
                &writes(&[("value", &format!("\"{}\"", "x".repeat(96)))], &[]),
                exact_policy,
            )
            .is_ok(),
            "packing must reserve the longer false commit literal on non-final records"
        );
    }

    #[test]
    fn current_format_supports_one_tombstone_key_larger_than_a_record() {
        let key = "deleted-key".repeat(24);
        let policy = TransactionPolicy::injected(2048, 32, 224, 8192);
        let records = encode_transaction("tombstone", &writes(&[], &[&key]), policy).unwrap();

        assert!(records.len() > 1);
        let store = replay_transactions(&records, policy).unwrap();
        assert!(store.is_empty());
    }

    #[test]
    fn current_replay_requires_one_final_commit_and_every_index() {
        let policy = reduced_policy();
        let records = encode_transaction(
            "complete",
            &writes(&[("value", &format!("\"{}\"", "x".repeat(96)))], &[]),
            policy,
        )
        .unwrap();
        assert!(records.len() > 2);
        let store = replay_transactions(&records, policy).unwrap();
        assert_eq!(
            store["value"].as_value_bytes(),
            format!("\"{}\"", "x".repeat(96)).as_bytes()
        );

        let mut missing = records.clone();
        missing.remove(1);
        assert!(replay_transactions(&missing, policy).is_err());

        let mut early_commit = records.clone();
        early_commit[0] = document(
            String::from_utf8(early_commit[0].as_value_bytes().to_vec())
                .unwrap()
                .replace("\"commit\":false", "\"commit\":true"),
        );
        assert!(replay_transactions(&early_commit, policy).is_err());
    }

    #[test]
    fn current_replay_rejects_malformed_base64_and_length_mismatch() {
        let policy = TransactionPolicy::injected(1024, 128, 256, 1024);
        let valid = encode_transaction("bad", &writes(&[("a", "1")], &[]), policy).unwrap();
        let raw = String::from_utf8(valid[0].as_value_bytes().to_vec()).unwrap();

        let malformed = vec![document(raw.replace("eyJz", "!!!!"))];
        assert!(replay_transactions(&malformed, policy).is_err());

        let wrong_logical = vec![document(
            raw.replace("\"logicalBytes\":27", "\"logicalBytes\":28"),
        )];
        assert!(replay_transactions(&wrong_logical, policy).is_err());

        let wrong_encoded = vec![document(
            raw.replace("\"encodedBytes\":36", "\"encodedBytes\":40"),
        )];
        assert!(replay_transactions(&wrong_encoded, policy).is_err());

        let out_of_order = vec![document(raw.replace(
            "\"format\":1,\"transactionId\":\"bad\"",
            "\"transactionId\":\"bad\",\"format\":1",
        ))];
        assert!(replay_transactions(&out_of_order, policy).is_err());
    }

    fn incomplete_prefix_fixture() -> (TransactionPolicy, CurrentRecord, String) {
        let policy = reduced_policy();
        let records = encode_transaction(
            "prefix-validation",
            &writes(&[("value", &format!("\"{}\"", "x".repeat(96)))], &[]),
            policy,
        )
        .unwrap();
        let first = crate::store::codec::decode_current_record(&records[0]).unwrap();
        assert!(!first.commit);
        let raw = String::from_utf8(records[0].as_value_bytes().to_vec()).unwrap();
        (policy, first, raw)
    }

    #[test]
    fn current_replay_rejects_wrong_encoding_in_incomplete_prefix() {
        let (policy, _, raw) = incomplete_prefix_fixture();
        let wrong_encoding = vec![document(
            raw.replace("\"encoding\":\"base64\"", "\"encoding\":\"gzip\""),
        )];
        assert!(replay_transactions(&wrong_encoding, policy).is_err());
    }

    #[test]
    fn current_replay_rejects_malformed_base64_in_incomplete_prefix() {
        let (policy, first, raw) = incomplete_prefix_fixture();
        let malformed_base64 = vec![document(raw.replace(
            &format!("\"payload\":\"{}\"", first.payload),
            "\"payload\":\"!!!!\"",
        ))];
        assert!(replay_transactions(&malformed_base64, policy).is_err());
    }

    #[test]
    fn current_replay_rejects_wrong_encoded_length_in_incomplete_prefix() {
        let (policy, first, raw) = incomplete_prefix_fixture();
        let wrong_encoded_length = vec![document(raw.replace(
            &format!("\"encodedBytes\":{}", first.encoded_bytes),
            &format!("\"encodedBytes\":{}", first.encoded_bytes + 4),
        ))];
        assert!(replay_transactions(&wrong_encoded_length, policy).is_err());
    }

    #[test]
    fn current_replay_rejects_wrong_logical_length_in_incomplete_prefix() {
        let (policy, first, raw) = incomplete_prefix_fixture();
        let wrong_logical_length = vec![document(raw.replace(
            &format!("\"logicalBytes\":{}", first.logical_bytes),
            "\"logicalBytes\":0",
        ))];
        assert!(replay_transactions(&wrong_logical_length, policy).is_err());
    }

    #[test]
    fn current_replay_rejects_count_requiring_more_nonempty_quartets() {
        let (policy, first, raw) = incomplete_prefix_fixture();
        let exact_quartet_count = first.encoded_bytes / 4;
        assert!(exact_quartet_count > first.count);
        let minimal_payload = raw.replace(
            &format!("\"payload\":\"{}\"", first.payload),
            "\"payload\":\"eyJz\"",
        );

        let exact_minimum = vec![document(minimal_payload.replace(
            &format!("\"count\":{}", first.count),
            &format!("\"count\":{exact_quartet_count}"),
        ))];
        assert!(
            replay_transactions(&exact_minimum, policy)
                .unwrap()
                .is_empty()
        );

        let one_quartet_short = vec![document(minimal_payload.replace(
            &format!("\"count\":{}", first.count),
            &format!("\"count\":{}", exact_quartet_count + 1),
        ))];
        assert!(replay_transactions(&one_quartet_short, policy).is_err());
    }

    #[test]
    fn current_replay_rejects_duplicates_conflicts_and_post_commit_chunks() {
        let policy = reduced_policy();
        let records = encode_transaction(
            "sequence",
            &writes(&[("value", &format!("\"{}\"", "x".repeat(96)))], &[]),
            policy,
        )
        .unwrap();

        let mut duplicate = records.clone();
        duplicate.insert(1, duplicate[0].clone());
        assert!(replay_transactions(&duplicate, policy).is_err());

        let mut conflicting = records.clone();
        conflicting[1] = document(
            String::from_utf8(conflicting[1].as_value_bytes().to_vec())
                .unwrap()
                .replace(
                    &format!("\"count\":{}", records.len()),
                    &format!("\"count\":{}", records.len() + 1),
                ),
        );
        assert!(replay_transactions(&conflicting, policy).is_err());

        let mut post_commit = records.clone();
        post_commit.push(records[0].clone());
        assert!(replay_transactions(&post_commit, policy).is_err());
    }

    #[test]
    fn branch_ending_before_commit_observes_no_transaction_writes() {
        let policy = reduced_policy();
        let mut records = encode_transaction(
            "prefix",
            &writes(&[("value", &format!("\"{}\"", "x".repeat(96)))], &[]),
            policy,
        )
        .unwrap();
        records.pop();

        let store: CodemodeStore = replay_transactions(&records, policy).unwrap();
        assert!(store.is_empty());
    }

    #[test]
    fn selected_branch_replay_applies_only_current_committed_transactions() {
        let policy = TransactionPolicy::injected(1024, 128, 256, 2048);
        let left = encode_transaction("left", &writes(&[("left", "1")], &[]), policy).unwrap();
        let right = encode_transaction("right", &writes(&[("right", "2")], &[]), policy).unwrap();
        let ignored = document(br#"{"set":{"old":true},"delete":[]}"#.to_vec());

        let mut selected = vec![ignored];
        selected.extend(left);
        let left_store = replay_transactions(&selected, policy).unwrap();
        assert_eq!(
            left_store.keys().map(String::as_str).collect::<Vec<_>>(),
            ["left"]
        );

        selected.extend(right);
        let right_store = replay_transactions(&selected, policy).unwrap();
        assert_eq!(
            right_store.keys().map(String::as_str).collect::<Vec<_>>(),
            ["left", "right"]
        );
    }

    #[test]
    fn delete_then_set_keeps_the_final_set() {
        let policy = TransactionPolicy::injected(1024, 128, 256, 1024);
        let writes = writes(&[("same", "42")], &["same"]);
        let records = encode_transaction("normalize", &writes, policy).unwrap();
        let record = crate::store::codec::decode_current_record(&records[0]).unwrap();
        let payload = STANDARD.decode(record.payload).unwrap();
        assert_eq!(payload, br#"{"set":{"same":42},"delete":[]}"#);

        let store = replay_transactions(&records, policy).unwrap();
        assert_eq!(store["same"].as_value_bytes(), b"42");
    }
}
