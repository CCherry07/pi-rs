use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rusqlite::{Connection, ErrorCode, Transaction, TransactionBehavior};

use crate::{DaemonError, PrivateDaemonDir};

/// Current `PRAGMA user_version` for `state.db`.
pub const SCHEMA_VERSION: i32 = 2;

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

CREATE TABLE IF NOT EXISTS oncall_groups (
    channel_id TEXT NOT NULL,
    conversation_id TEXT NOT NULL,
    workspace TEXT NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    PRIMARY KEY (channel_id, conversation_id)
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

#[derive(Debug)]
struct DaemonStoreInner {
    db_path: PathBuf,
    conn: Mutex<Connection>,
}

/// Thread-safe bundled SQLite WAL state store (`<agent_dir>/daemon/state.db`).
#[derive(Debug, Clone)]
pub struct DaemonStore {
    inner: Arc<DaemonStoreInner>,
}

impl DaemonStore {
    pub fn open(dir: &PrivateDaemonDir) -> Result<Self, DaemonError> {
        let db_path = dir.state_db_path();
        let wal_path = companion_path(&db_path, "-wal");
        let shm_path = companion_path(&db_path, "-shm");

        // Pre-create or validate `state.db` with `0600` permissions before SQLite opens it,
        // so SQLite inherits `0600` when creating `-wal` and `-shm` files.
        let precreated = dir.ensure_private_file(&db_path)?;
        drop(precreated);
        dir.enforce_companion_file_permissions(&wal_path, true)?;
        dir.enforce_companion_file_permissions(&shm_path, true)?;

        let mut conn = Connection::open(&db_path).map_err(classify_sqlite_error)?;
        conn.busy_timeout(Duration::from_millis(5_000))
            .map_err(classify_sqlite_error)?;

        let journal_mode: String = conn
            .query_row("PRAGMA journal_mode = WAL;", [], |row| row.get(0))
            .map_err(classify_sqlite_error)?;
        if !journal_mode.eq_ignore_ascii_case("wal") {
            return Err(DaemonError::FatalStorage(format!(
                "SQLite WAL mode could not be enabled for {} (got {journal_mode})",
                db_path.display()
            )));
        }

        conn.execute_batch(
            "PRAGMA synchronous = NORMAL;
             PRAGMA wal_autocheckpoint = 1000;
             PRAGMA journal_size_limit = 5242880;
             PRAGMA foreign_keys = ON;",
        )
        .map_err(classify_sqlite_error)?;

        let quick_check: String = conn
            .query_row("PRAGMA quick_check;", [], |row| row.get(0))
            .map_err(classify_sqlite_error)?;
        if !quick_check.eq_ignore_ascii_case("ok") {
            return Err(DaemonError::FatalStorage(format!(
                "SQLite quick_check failed for {}: {quick_check}",
                db_path.display()
            )));
        }

        initialize_or_migrate(&mut conn)?;

        dir.enforce_companion_file_permissions(&db_path, false)?;
        dir.enforce_companion_file_permissions(&wal_path, false)?;
        dir.enforce_companion_file_permissions(&shm_path, false)?;

        Ok(Self {
            inner: Arc::new(DaemonStoreInner {
                db_path,
                conn: Mutex::new(conn),
            }),
        })
    }

    pub fn path(&self) -> &Path {
        &self.inner.db_path
    }

    pub fn schema_version(&self) -> Result<i32, DaemonError> {
        self.with_conn(|conn| {
            conn.query_row("PRAGMA user_version;", [], |row| row.get(0))
                .map_err(classify_sqlite_error)
        })
    }

    pub(crate) fn with_conn<T>(
        &self,
        f: impl FnOnce(&mut Connection) -> Result<T, DaemonError>,
    ) -> Result<T, DaemonError> {
        let mut guard = self
            .inner
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        f(&mut guard)
    }

    pub(crate) fn with_immediate_tx<T>(
        &self,
        f: impl FnOnce(&Transaction<'_>) -> Result<T, DaemonError>,
    ) -> Result<T, DaemonError> {
        self.with_conn(|conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(classify_sqlite_error)?;
            let outcome = f(&tx)?;
            tx.commit().map_err(classify_sqlite_error)?;
            Ok(outcome)
        })
    }
}

fn initialize_or_migrate(conn: &mut Connection) -> Result<(), DaemonError> {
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

fn companion_path(db_path: &Path, suffix: &str) -> PathBuf {
    let mut os = db_path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_future_schema_version_as_fatal_storage() {
        let sandbox = tempfile::tempdir().expect("create tempdir");
        let dir = PrivateDaemonDir::open(&sandbox.path().join("agent")).expect("open daemon dir");
        let store = DaemonStore::open(&dir).expect("open v1 store");
        store
            .with_conn(|conn| {
                conn.execute_batch("PRAGMA user_version = 999;")
                    .map_err(classify_sqlite_error)
            })
            .expect("bump user_version to unsupported future version");
        drop(store);

        let err = DaemonStore::open(&dir).expect_err("future schema version must fail");
        assert!(
            err.is_fatal_storage(),
            "future schema version must be FatalStorage, got: {err:?}"
        );
    }

    #[test]
    fn classifies_busy_and_locked_sqlite_errors_as_transient() {
        let busy = rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
            Some("database is locked".to_owned()),
        );
        let corrupt = rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CORRUPT),
            Some("database disk image is malformed".to_owned()),
        );

        assert!(classify_sqlite_error(busy).is_transient_storage());
        assert!(classify_sqlite_error(corrupt).is_fatal_storage());
    }

    #[test]
    fn migrates_v1_state_db_to_v2_adding_outbox_attachments_json() {
        let sandbox = tempfile::tempdir().expect("create tempdir");
        let dir = PrivateDaemonDir::open(&sandbox.path().join("agent")).expect("open daemon dir");
        let db_path = dir.state_db_path();
        {
            let precreated = dir
                .ensure_private_file(&db_path)
                .expect("precreate private state.db");
            drop(precreated);

            let conn = Connection::open(&db_path).expect("open raw v1 sqlite connection");
            conn.execute_batch(
                "CREATE TABLE outbox_items (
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
                INSERT INTO outbox_items (
                    delivery_id, target_thread_key, target_json, level, title, body,
                    reply_to_message_id, approval_id, actions_json, topic_key, workspace,
                    status, attempt_count, next_attempt_at_ms, created_at_ms, updated_at_ms
                ) VALUES (
                    'v1-row-1', NULL, NULL, '\"digest\"', 'Legacy v1', 'Existing body',
                    NULL, NULL, '[]', NULL, 'ws-legacy',
                    'local_retained', 0, 1000, 1000, 1000
                );
                PRAGMA user_version = 1;",
            )
            .expect("seed v1 schema and row");
        }

        let store = DaemonStore::open(&dir).expect("migrate v1 state.db to v2");
        assert_eq!(
            store.schema_version().expect("read schema version"),
            2,
            "migrated state.db must be at schema version 2"
        );
        let attachments_json: String = store
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT attachments_json FROM outbox_items WHERE delivery_id = 'v1-row-1'",
                    [],
                    |row| row.get(0),
                )
                .map_err(classify_sqlite_error)
            })
            .expect("query migrated attachments_json column");
        assert_eq!(attachments_json, "[]");

        // Verify idempotency when user_version is set back to 1 with attachments_json already present.
        store
            .with_conn(|conn| {
                conn.execute_batch("PRAGMA user_version = 1;")
                    .map_err(classify_sqlite_error)
            })
            .expect("rewind user_version to 1 for idempotency check");
        drop(store);

        let reopened = DaemonStore::open(&dir).expect("idempotent v1->v2 migration");
        assert_eq!(reopened.schema_version().expect("schema version"), 2);

        let outbox =
            crate::DurableOutbox::new(reopened.clone(), crate::PairingService::new(reopened));
        let migrated = outbox
            .get_record("v1-row-1")
            .expect("decode migrated v1 row via DurableOutbox")
            .expect("migrated v1 row must exist");
        assert_eq!(migrated.body, "Existing body");
        assert!(migrated.attachments.is_empty());
    }
}
