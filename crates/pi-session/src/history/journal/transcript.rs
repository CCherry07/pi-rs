//! Lightweight decoding for the built-in, read-only transcript projection.

use std::sync::Arc;

use serde::Deserialize;
use serde_json::value::RawValue;

use crate::history::{CustomEntry, SessionEntry, SessionMutation, SessionRecord};

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum EntryKind {
    Entry,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum CustomKind {
    Custom,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CustomMutation<'a> {
    #[serde(rename = "kind")]
    _kind: EntryKind,
    #[serde(rename = "type")]
    _entry_type: CustomKind,
    seq: u64,
    #[serde(
        default,
        deserialize_with = "crate::history::types::strict_optional::deserialize"
    )]
    lane: Option<String>,
    id: String,
    #[serde(deserialize_with = "crate::history::types::required_nullable::deserialize")]
    parent_id: Option<String>,
    #[serde(rename = "timestamp", with = "crate::history::types::iso_timestamp_ms")]
    timestamp_ms: i64,
    custom_type: String,
    #[serde(borrow)]
    data: Option<&'a RawValue>,
}

pub(super) fn decode_custom_mutation(line: &[u8]) -> Result<SessionMutation, serde_json::Error> {
    let custom: CustomMutation<'_> =
        pi_core::json::from_slice_with_max_depth(line, crate::history::SESSION_JSON_MAX_DEPTH)?;
    // Native provenance participates in the default context. All other custom
    // state is for extension projectors/runtime restoration, never display.
    // RawValue scans JSON syntax without allocating the opaque payload tree.
    let data = if matches!(
        custom.custom_type.as_str(),
        crate::history::ISOLATED_CONTEXT_TYPE | crate::history::ISOLATED_ORIGIN_TYPE
    ) {
        custom
            .data
            .map(|data| {
                pi_core::json::from_str_with_max_depth(
                    data.get(),
                    crate::history::SESSION_JSON_MAX_DEPTH,
                )
            })
            .transpose()?
    } else {
        None
    };
    Ok(SessionMutation::Entry {
        lane: custom.lane,
        record: Arc::new(SessionRecord {
            id: custom.id,
            seq: custom.seq,
            parent_id: custom.parent_id,
            timestamp_ms: custom.timestamp_ms,
            entry: Arc::new(SessionEntry::Custom(CustomEntry {
                custom_type: custom.custom_type,
                data,
            })),
        }),
    })
}
