pub mod fs_guard;
pub mod schema;
#[cfg(test)]
mod tests;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rusqlite::{Connection, Transaction, TransactionBehavior};

use crate::DaemonError;

pub use fs_guard::PrivateDaemonDir;
pub use schema::SCHEMA_VERSION;
pub(crate) use schema::classify_sqlite_error;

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

        schema::initialize_or_migrate(&mut conn)?;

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

fn companion_path(db_path: &Path, suffix: &str) -> PathBuf {
    let mut os = db_path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}
