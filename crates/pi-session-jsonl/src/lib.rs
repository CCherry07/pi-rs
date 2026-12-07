#![forbid(unsafe_code)]

//! Local filesystem Pi v4 `.jsonl` session storage adapter for the Coding domain.
//!
//! Implements [`pi_session_store::SessionJournalBackend`] and
//! [`pi_session_store::SessionRepository`] on local `.jsonl` files, preserving
//! lazy first-message materialization, `same_file` writer identity checks,
//! torn-tail repair, atomic fork writes, and non-destructive staged imports.

mod backend;
mod import;
mod paths;
mod repo;
mod store;
mod writer;

pub use backend::JsonlJournalBackend;
pub use import::{StagedSessionImport, stage_session_import};
pub use paths::{comparable_path, isolated_session_directory, isolated_session_path};
pub use repo::{ExactSessionIdResolution, JsonlSessionRepo, NewSessionTarget};
pub use store::{
    JsonlSessionMetadata, create_deferred_jsonl, create_jsonl, fork_jsonl_to_path, jsonl_metadata,
    open_jsonl, open_jsonl_handle, read_jsonl, read_jsonl_transcript,
};
