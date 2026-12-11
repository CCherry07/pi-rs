use rusqlite::{Connection, ErrorCode, Transaction, TransactionBehavior};

use crate::DaemonError;

/// Current `PRAGMA user_version` for `state.db`.
pub const SCHEMA_VERSION: i32 = 3;

const SCHEMA_V1_DDL: &str = "
CREATE TABLE IF NOT EXISTS daemon_meta (
    key TEXT PRIMARY KEY,
    value_json TEXT NOT NULL,
    updated_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS pairing_codes (
    channel_id TEXT NOT NULL,
    code TEXT NOT NULL,
    issued_at_ms INTEGER NOT NULL,
    expires_at_ms INTEGER NOT NULL,
    failed_attempts INTEGER NOT NULL DEFAULT 0,
    redeemed_at_ms INTEGER,
    redeemed_by TEXT,
    PRIMARY KEY (channel_id, code)
);

CREATE TABLE IF NOT EXISTS owner_pairings (
    channel_id TEXT PRIMARY KEY,
    owner_user_id TEXT NOT NULL,
    paired_thread_json TEXT NOT NULL,
    paired_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS inbox_dedupe (
    channel_id TEXT NOT NULL,
    dedupe_key TEXT NOT NULL,
    receipt_id TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    expires_at_ms INTEGER NOT NULL,
    PRIMARY KEY (channel_id, dedupe_key)
);

CREATE INDEX IF NOT EXISTS idx_inbox_dedupe_expires
    ON inbox_dedupe(expires_at_ms);

CREATE TABLE IF NOT EXISTS inbox_events (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    event_id TEXT NOT NULL UNIQUE,
    claim_id TEXT UNIQUE,
    thread_key TEXT NOT NULL,
    thread_json TEXT NOT NULL,
    access_profile_json TEXT NOT NULL,
    coalesce_key TEXT,
    envelopes_json TEXT NOT NULL,
    status TEXT NOT NULL CHECK (status IN ('pending', 'claimed', 'completed')),
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    ready_at_ms INTEGER NOT NULL,
    claimed_at_ms INTEGER,
    completed_at_ms INTEGER,
    attempt_count INTEGER NOT NULL DEFAULT 0,
    recovered_from_crash INTEGER NOT NULL DEFAULT 0
);

CREATE UNIQUE INDEX IF NOT EXISTS idx_inbox_one_active_claim_per_thread
    ON inbox_events(thread_key)
    WHERE status = 'claimed';

CREATE INDEX IF NOT EXISTS idx_inbox_ready_queue
    ON inbox_events(status, ready_at_ms, seq);

CREATE INDEX IF NOT EXISTS idx_inbox_coalesce_lookup
    ON inbox_events(thread_key, coalesce_key, status);

CREATE TABLE IF NOT EXISTS outbox_items (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    delivery_id TEXT NOT NULL UNIQUE,
    target_thread_key TEXT,
    target_json TEXT,
    level TEXT NOT NULL,
    title TEXT,
    body TEXT NOT NULL,
    reply_to_message_id TEXT,
    approval_id TEXT,
    actions_json TEXT NOT NULL,
    attachments_json TEXT NOT NULL DEFAULT '[]',
    topic_key TEXT,
    workspace TEXT,
    status TEXT NOT NULL CHECK (
        status IN (
            'pending',
            'held_for_quiet_hours',
            'delivered',
            'merged',
            'local_retained',
            'dead_letter'
        )
    ),
    attempt_count INTEGER NOT NULL DEFAULT 0,
    next_attempt_at_ms INTEGER NOT NULL,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    delivered_at_ms INTEGER,
    external_message_id TEXT,
    last_error TEXT,
    merged_into_delivery_id TEXT,
    claim_token TEXT,
    lease_until_ms INTEGER
);

CREATE INDEX IF NOT EXISTS idx_outbox_dispatch_due
    ON outbox_items(status, next_attempt_at_ms, seq);

CREATE INDEX IF NOT EXISTS idx_outbox_quiet_merge
    ON outbox_items(status, target_thread_key, workspace, seq);

CREATE TABLE IF NOT EXISTS notification_log (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    delivery_id TEXT NOT NULL UNIQUE,
    workspace TEXT,
    topic_key TEXT,
    level TEXT NOT NULL,
    title TEXT,
    summary TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_notification_log_workspace_time
    ON notification_log(workspace, created_at_ms DESC, seq DESC);

CREATE INDEX IF NOT EXISTS idx_notification_log_time
    ON notification_log(created_at_ms DESC, seq DESC);

CREATE TABLE IF NOT EXISTS task_checkpoints (
    scope_key TEXT PRIMARY KEY,
    workspace TEXT,
    summary TEXT NOT NULL,
    waiting_for TEXT,
    updated_at_ms INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_task_checkpoints_workspace
    ON task_checkpoints(workspace, updated_at_ms DESC);

CREATE TABLE IF NOT EXISTS pending_approvals (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    approval_id TEXT NOT NULL UNIQUE,
    session_id TEXT NOT NULL,
    run_id TEXT NOT NULL,
    tool_call_id TEXT NOT NULL,
    tool_name TEXT NOT NULL,
    canonical_args_json TEXT NOT NULL,
    canonical_args_hash TEXT NOT NULL,
    summary TEXT NOT NULL,
    thread_json TEXT,
    workspace TEXT,
    status TEXT NOT NULL CHECK (
        status IN ('pending', 'approved', 'rejected', 'revised', 'expired')
    ),
    created_at_ms INTEGER NOT NULL,
    expires_at_ms INTEGER NOT NULL,
    resolved_at_ms INTEGER,
    resolved_by TEXT,
    resolution_note TEXT
);

CREATE INDEX IF NOT EXISTS idx_pending_approvals_status_created
    ON pending_approvals(status, created_at_ms, seq);

CREATE INDEX IF NOT EXISTS idx_pending_approvals_session_status
    ON pending_approvals(session_id, status, seq);

CREATE TABLE IF NOT EXISTS approval_grants (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    grant_id TEXT NOT NULL UNIQUE,
    approval_id TEXT NOT NULL,
    session_id TEXT NOT NULL,
    tool_name TEXT NOT NULL,
    canonical_args_hash TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    expires_at_ms INTEGER NOT NULL,
    consumed_at_ms INTEGER
);

CREATE INDEX IF NOT EXISTS idx_approval_grants_lookup
    ON approval_grants(session_id, tool_name, canonical_args_hash, consumed_at_ms, expires_at_ms, seq);
";

const SCHEMA_V3_DDL: &str = "
CREATE TABLE IF NOT EXISTS dreaming_state (
    singleton_id INTEGER PRIMARY KEY CHECK (singleton_id = 1),
    last_dream_at_ms INTEGER NOT NULL DEFAULT 0,
    cooldown_until_ms INTEGER NOT NULL DEFAULT 0,
    last_dream_session_id TEXT,
    last_reviewed_mtime_ms INTEGER NOT NULL DEFAULT 0,
    last_status TEXT NOT NULL DEFAULT 'never',
    last_summary TEXT
);
";

pub(super) fn initialize_or_migrate(conn: &mut Connection) -> Result<(), DaemonError> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(classify_sqlite_error)?;
    let user_version: i32 = tx
        .query_row("PRAGMA user_version;", [], |row| row.get(0))
        .map_err(classify_sqlite_error)?;

    if !(0..=SCHEMA_VERSION).contains(&user_version) {
        return Err(DaemonError::FatalStorage(format!(
            "unsupported daemon state.db schema version {user_version} (supported: 0..={SCHEMA_VERSION})"
        )));
    }

    tx.execute_batch(SCHEMA_V1_DDL)
        .map_err(classify_sqlite_error)?;
    if user_version < 2 && !table_has_column(&tx, "outbox_items", "attachments_json")? {
        tx.execute_batch(
            "ALTER TABLE outbox_items ADD COLUMN attachments_json TEXT NOT NULL DEFAULT '[]';",
        )
        .map_err(classify_sqlite_error)?;
    }
    if user_version < 3 {
        tx.execute_batch(SCHEMA_V3_DDL)
            .map_err(classify_sqlite_error)?;
    }
    if user_version < SCHEMA_VERSION {
        tx.execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION};"))
            .map_err(classify_sqlite_error)?;
    }
    tx.commit().map_err(classify_sqlite_error)?;
    Ok(())
}

fn table_has_column(tx: &Transaction<'_>, table: &str, column: &str) -> Result<bool, DaemonError> {
    let mut stmt = tx
        .prepare(&format!("PRAGMA table_info({table});"))
        .map_err(classify_sqlite_error)?;
    let mut rows = stmt.query([]).map_err(classify_sqlite_error)?;
    while let Some(row) = rows.next().map_err(classify_sqlite_error)? {
        let name: String = row.get(1).map_err(classify_sqlite_error)?;
        if name == column {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(crate) fn classify_sqlite_error(error: rusqlite::Error) -> DaemonError {
    if let rusqlite::Error::SqliteFailure(ffi_error, _) = &error {
        match ffi_error.code {
            ErrorCode::DatabaseBusy
            | ErrorCode::DatabaseLocked
            | ErrorCode::OperationInterrupted
            | ErrorCode::SystemIoFailure
            | ErrorCode::OutOfMemory
            | ErrorCode::DiskFull => {
                return DaemonError::TransientStorage(error.to_string());
            }
            ErrorCode::DatabaseCorrupt
            | ErrorCode::NotADatabase
            | ErrorCode::ReadOnly
            | ErrorCode::CannotOpen
            | ErrorCode::PermissionDenied => {
                return DaemonError::FatalStorage(error.to_string());
            }
            _ => {}
        }
    }

    let lowered = error.to_string().to_ascii_lowercase();
    if lowered.contains("database is locked") || lowered.contains("database table is locked") {
        return DaemonError::TransientStorage(error.to_string());
    }
    DaemonError::FatalStorage(error.to_string())
}
