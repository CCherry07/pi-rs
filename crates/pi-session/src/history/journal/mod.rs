//! Durable Pi v4 session journal.
//!
//! This module owns mutation sequencing, state projection, validation, JSONL
//! persistence, and repositories. The
//! crate root re-exports the stable session interface; the module layout keeps
//! persistence details local to their owning implementation.

mod backend;
mod jsonl;
mod reducer;
mod repo;
mod state;
mod transcript;
mod usage;
mod validation;
mod writer;

pub use backend::{JsonlJournalBackend, SessionJournalBackend};
pub(crate) use jsonl::decode_mutation_raw;
#[cfg(test)]
pub(crate) use jsonl::decode_session_record;
pub use jsonl::{IntoJournalMessage, SessionStore, normalize_entry_for_commit};
pub use reducer::{
    EffectiveLaneConfiguration, LaneOperationState, LaneReductionInput, LaneReductionResult,
    LaneState, LaneStepState, NewestOwnEntryState, OperationTargetState, RecordLogCorruption,
    RecordLogCorruptionReason, RecordLogSlice, TerminalFailureSource, TerminalFailureState,
    ToolBatchCallState, ToolBatchState, reduce_lane_state, validate_record_log,
};
pub use repo::{ExactSessionIdResolution, JsonlSessionRepo, NewSessionTarget};
pub use usage::{aggregate_document_usage, aggregate_session_usage, session_entry_usage};

pub use reducer::reduce_lane_operation;
pub use repo::validate_session_id;
