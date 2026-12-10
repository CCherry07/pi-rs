#![forbid(unsafe_code)]

//! Domain-neutral single-owner Always-On daemon kernel (`pi-daemon`).
//!
//! Owns the `0700`/`0600` private state directory guard, bundled SQLite WAL state store,
//! 6-digit owner pairing & oncall group registry, and durable event inbox.

pub mod fs_guard;
pub mod inbox;
pub mod pairing;
pub mod store;

use std::path::PathBuf;

pub use fs_guard::PrivateDaemonDir;
pub use inbox::{
    AdmitOutcome, DEDUPE_TTL_MS, DEFAULT_ALERT_COALESCE_WINDOW_MS, DurableInbox, InboxClaim,
};
pub use pairing::{AccessProfile, MAX_PAIRING_CODE_ATTEMPTS, PAIRING_CODE_TTL_MS, PairingService};
pub use store::{DaemonStore, SCHEMA_VERSION};

/// Errors produced by `pi-daemon` filesystem guards, SQLite persistence, pairing, and queues.
#[derive(Debug, thiserror::Error)]
pub enum DaemonError {
    #[error("daemon is already running (lock held at {lock_path})")]
    AlreadyRunning { lock_path: PathBuf },
    #[error("insecure daemon state path: {0}")]
    InsecurePath(String),
    #[error("fatal daemon storage failure: {0}")]
    FatalStorage(String),
    #[error("transient daemon storage failure: {0}")]
    TransientStorage(String),
    #[error("invalid daemon input: {0}")]
    InvalidInput(String),
    #[error("daemon I/O error: {0}")]
    Io(#[from] std::io::Error),
}

impl DaemonError {
    pub fn is_already_running(&self) -> bool {
        matches!(self, Self::AlreadyRunning { .. })
    }

    pub fn is_fatal_storage(&self) -> bool {
        matches!(self, Self::FatalStorage(_))
    }

    pub fn is_transient_storage(&self) -> bool {
        matches!(self, Self::TransientStorage(_))
    }
}
