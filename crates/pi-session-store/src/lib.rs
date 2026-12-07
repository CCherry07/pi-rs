#![forbid(unsafe_code)]

//! Domain-neutral, zero-disk Pi v4 session store, context projection, recovery
//! reduction, pure JSONL codec, and pluggable storage backend abstractions.
//!
//! This crate performs zero filesystem I/O. Hosts that store sessions in local
//! `.jsonl` files (such as `pi-session-jsonl`), SQLite, Postgres, Redis, S3, or
//! memory implement [`SessionJournalBackend`] and optionally [`SessionRepository`].

mod backend;
mod codec;
mod projection;
mod provenance;
mod raw_json;
mod reducer;
mod repository;
mod state;
mod store;
mod system_snapshot;
mod transcript;
mod types;
mod usage;
mod validation;

pub use backend::{
    ForkRollbackGuard, LoadedSessionJournal, SessionBackendFactory, SessionBackendSpec,
    SessionJournalBackend, StagedSessionFork,
};
pub use codec::{
    DecodedJsonl, DecodedSessionState, JsonlTailRepair, decode_header_line, decode_jsonl_bytes,
    decode_jsonl_transcript_bytes, decode_mutation_raw, decode_session_record, encode_header_line,
    encode_mutation_line, encode_mutations_jsonl, encode_session_jsonl, normalize_entry_for_commit,
    validate_header, write_json_line,
};
pub use projection::{
    ContextEntryTransform, CustomEntryContextMessageProjector, SessionContext,
    SessionContextBuildOptions, SessionModel, agent_message_to_provider_message,
    agent_message_to_runtime_message, annotate_compaction, build_context_entries,
    build_session_context, build_session_context_and_entries, default_context_entry_transform,
    is_interrupted_assistant, project_session_entries, session_entry_to_context_messages,
    validate_context_edit,
};
pub use provenance::{
    CUSTOM_TYPE as ISOLATED_CONTEXT_TYPE, InheritedSessionContext, IsolatedContextSeed,
    ORIGIN_CUSTOM_TYPE as ISOLATED_ORIGIN_TYPE, fork_entries,
    is_seed as is_inherited_context_entry, retain_recent_turns,
};
pub use reducer::{
    EffectiveLaneConfiguration, LaneOperationState, LaneReductionInput, LaneReductionResult,
    LaneState, LaneStepState, NewestOwnEntryState, OperationTargetState, RecordLogCorruption,
    RecordLogCorruptionReason, RecordLogSlice, TerminalFailureSource, TerminalFailureState,
    ToolBatchCallState, ToolBatchState, reduce_lane_operation, reduce_lane_state,
    validate_record_log,
};
pub use repository::{InMemorySessionRepository, SessionRepository};
pub use store::{IntoJournalMessage, SessionStore};
pub use system_snapshot::current_system_snapshot;
pub use types::*;
pub use usage::{aggregate_document_usage, aggregate_session_usage, session_entry_usage};

pub fn validate_session_id(id: &str) -> Result<(), HistoryError> {
    let valid_edge = |byte: u8| byte.is_ascii_alphanumeric();
    let bytes = id.as_bytes();
    let valid = bytes.first().is_some_and(|byte| valid_edge(*byte))
        && bytes.last().is_some_and(|byte| valid_edge(*byte))
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'));
    if valid {
        Ok(())
    } else {
        Err(HistoryError::InvalidPayload(
            "session id must be non-empty, contain only alphanumeric characters, '-', '_', and '.', and start and end with an alphanumeric character"
                .to_string(),
        ))
    }
}

pub(crate) use pi_utils::time::unix_timestamp_ms as now_ms;

pub(crate) fn next_unique_id(_kind: &str) -> String {
    uuid::Uuid::now_v7().to_string()
}

#[cfg(test)]
pub(crate) fn test_raw_json(
    value: serde_json::Value,
) -> std::sync::Arc<serde_json::value::RawValue> {
    raw_json::document(&value).expect("test JSON serializes")
}
