//! SQLite engine: connection management, in-process write serialization gate,
//! WAL setup, schema migrations, corruption recovery, and recovery circuit breaker.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, Weak};

use chrono::{DateTime, Utc};
use fs2::FileExt;
use pi_core::AbortSignal;
use rusqlite::{Connection, OpenFlags, OptionalExtension, params, params_from_iter};
use serde::{Deserialize, Serialize};

use crate::model::{StoreError, canonical_storage_path};

pub(crate) const SCHEMA_VERSION: i64 = 5;
const RECOVERY_CIRCUIT_LIMIT: usize = 3;
const RECOVERY_CIRCUIT_WINDOW_MS: i64 = 5 * 60 * 1_000;

#[derive(Debug, Default, Deserialize, Serialize)]
struct RecoveryCircuitState {
    #[serde(default)]
    failures: Vec<i64>,
}

#[derive(Debug, Clone)]
pub(crate) struct SqliteEngine {
    pub(crate) path: PathBuf,
    pub(crate) session_roots: Vec<PathBuf>,
    pub(crate) write_gate: Arc<Mutex<()>>,
}

fn shared_write_gate(path: &Path) -> Arc<Mutex<()>> {
    static GATES: OnceLock<Mutex<std::collections::HashMap<PathBuf, Weak<Mutex<()>>>>> =
        OnceLock::new();
    let gates = GATES.get_or_init(|| Mutex::new(std::collections::HashMap::new()));
    let mut gates = gates
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(gate) = gates.get(path).and_then(Weak::upgrade) {
        return gate;
    }
    gates.retain(|_, gate| gate.strong_count() > 0);
    let gate = Arc::new(Mutex::new(()));
    gates.insert(path.to_path_buf(), Arc::downgrade(&gate));
    gate
}

pub(crate) fn check_cancelled(signals: &[AbortSignal]) -> Result<(), StoreError> {
    if signals.iter().any(AbortSignal::is_aborted) {
        Err(StoreError::Aborted)
    } else {
        Ok(())
    }
}

impl SqliteEngine {
    pub(crate) fn new(path: PathBuf, session_roots: Vec<PathBuf>) -> Result<Self, StoreError> {
        let path = canonical_storage_path(&path)?;
        let engine = Self {
            write_gate: shared_write_gate(&path),
            path,
            session_roots,
        };
        engine.open()?;
        Ok(engine)
    }

    pub(crate) fn session_roots(&self) -> &[PathBuf] {
        &self.session_roots
    }

    pub(crate) fn open(&self) -> Result<Connection, StoreError> {
        let _write = self.lock_writes();
        self.open_uncoordinated()
    }

    pub(crate) fn open_uncoordinated(&self) -> Result<Connection, StoreError> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        match self.open_once() {
            Ok(connection) => Ok(connection),
            Err(error) if database_is_corrupt(&error) && self.path.exists() => {
                self.recover_corrupt_database()?;
                self.open_once().map_err(StoreError::Database)
            }
            Err(error) => Err(StoreError::Database(error)),
        }
    }

    pub(crate) fn lock_writes(&self) -> MutexGuard<'_, ()> {
        self.write_gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn checkpoint(&self) -> Result<(), StoreError> {
        let _write = self.lock_writes();
        self.open_uncoordinated()?
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
        Ok(())
    }

    fn open_once(&self) -> Result<Connection, rusqlite::Error> {
        let connection = Connection::open(&self.path)?;
        connection.busy_timeout(std::time::Duration::from_millis(5_000))?;
        connection.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA wal_autocheckpoint=1000;
             PRAGMA journal_size_limit=5242880;
             PRAGMA foreign_keys=ON;",
        )?;
        initialize_schema(&connection)?;
        let check: String = connection.query_row("PRAGMA quick_check", [], |row| row.get(0))?;
        if check != "ok" {
            return Err(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CORRUPT),
                Some(format!("SQLite quick_check failed after open: {check}")),
            ));
        }
        Ok(connection)
    }

    fn recover_corrupt_database(&self) -> Result<(), StoreError> {
        let parent = self.path.parent().expect("database path has a parent");
        fs::create_dir_all(parent)?;
        let lock_path = parent.join(".sessions.db.recovery.lock");
        let lock = fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(lock_path)?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            match lock.try_lock_exclusive() {
                Ok(()) => break,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    if std::time::Instant::now() >= deadline {
                        return Err(StoreError::Io(std::io::Error::new(
                            std::io::ErrorKind::TimedOut,
                            format!(
                                "SQLite recovery already in progress for {}; timed out after 5000ms",
                                self.path.display()
                            ),
                        )));
                    }
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                Err(error) => return Err(StoreError::Io(error)),
            }
        }
        let result = (|| {
            if self.open_once().is_ok() {
                self.clear_recovery_failures_best_effort();
                return Ok(());
            }
            self.assert_recovery_circuit_closed()?;
            let recovery = (|| {
                self.cleanup_database_recovery_artifacts();
                let backup_base = self.corrupt_backup_base();
                if self
                    .rebuild_database_from_readable_rows(&backup_base)
                    .is_err()
                {
                    self.move_database_files_to_backup(&backup_base)?;
                }
                self.open_once().map_err(StoreError::Database)?;
                self.cleanup_database_recovery_artifacts();
                Ok(())
            })();
            match recovery {
                Ok(()) => {
                    self.clear_recovery_failures_best_effort();
                    Ok(())
                }
                Err(error) => {
                    self.record_recovery_failure_best_effort();
                    Err(error)
                }
            }
        })();
        let unlock = lock.unlock();
        match (result, unlock) {
            (Err(error), _) => Err(error),
            (Ok(()), Err(error)) => Err(StoreError::Io(error)),
            (Ok(()), Ok(())) => Ok(()),
        }
    }

    fn rebuild_database_from_readable_rows(&self, backup_base: &Path) -> Result<(), StoreError> {
        let temporary = self.path.with_file_name(format!(
            "{}.rebuild-{}-{}.tmp",
            self.path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("sessions.db"),
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        remove_database_file_set(&temporary);
        let rebuilt = (|| -> Result<(), StoreError> {
            let source = Connection::open_with_flags(
                &self.path,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )?;
            let target = Connection::open(&temporary)?;
            target.execute_batch("PRAGMA journal_mode=DELETE; PRAGMA foreign_keys=OFF;")?;
            initialize_schema(&target)?;
            for (table, columns) in [
                ("extension_metadata", &["key", "value"][..]),
                (
                    "sessions",
                    &[
                        "id",
                        "project",
                        "cwd",
                        "source",
                        "parent_session_id",
                        "title",
                        "started_at",
                        "ended_at",
                        "message_count",
                    ][..],
                ),
                (
                    "messages",
                    &[
                        "id",
                        "session_id",
                        "seq",
                        "role",
                        "content",
                        "timestamp",
                        "tool_calls",
                        "tool_name",
                        "tool_call_id",
                        "tool_args",
                    ][..],
                ),
                (
                    "session_files",
                    &["path", "session_id", "size", "mtime_ms", "indexed_at"][..],
                ),
                (
                    "memories",
                    &[
                        "id",
                        "project",
                        "target",
                        "category",
                        "content",
                        "failure_reason",
                        "tool_state",
                        "corrected_to",
                        "created",
                        "last_referenced",
                    ][..],
                ),
            ] {
                copy_readable_rows(&source, &target, table, columns)?;
            }
            target.execute_batch(
                "INSERT INTO message_fts(message_fts) VALUES('rebuild');
                 INSERT INTO memory_fts(memory_fts) VALUES('rebuild');",
            )?;
            let foreign_key_violations: i64 =
                target.query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |row| {
                    row.get(0)
                })?;
            if foreign_key_violations != 0 {
                return Err(StoreError::Io(std::io::Error::other(format!(
                    "SQLite foreign_key_check failed after rebuild ({foreign_key_violations} violations)"
                ))));
            }
            let check: String = target.query_row("PRAGMA quick_check", [], |row| row.get(0))?;
            if check != "ok" {
                return Err(StoreError::Io(std::io::Error::other(format!(
                    "SQLite quick_check failed after corruption rebuild: {check}"
                ))));
            }
            target
                .close()
                .map_err(|(_, error)| StoreError::Database(error))?;
            source
                .close()
                .map_err(|(_, error)| StoreError::Database(error))?;
            Ok(())
        })();
        if let Err(error) = rebuilt {
            remove_database_file_set(&temporary);
            return Err(error);
        }
        let moved = self.move_database_files_to_backup(backup_base)?;
        if let Err(error) = fs::rename(&temporary, &self.path) {
            for (original, backup) in moved.into_iter().rev() {
                if backup.exists() {
                    let _ = fs::remove_file(&original);
                    let _ = fs::rename(backup, original);
                }
            }
            remove_database_file_set(&temporary);
            return Err(StoreError::Io(error));
        }
        remove_database_file_set(&temporary);
        Ok(())
    }

    fn corrupt_backup_base(&self) -> PathBuf {
        PathBuf::from(format!(
            "{}.corrupt-{}-{}-{}",
            self.path.display(),
            Utc::now().format("%Y-%m-%dT%H-%M-%S-%3fZ"),
            std::process::id(),
            &uuid::Uuid::new_v4().simple().to_string()[..6]
        ))
    }

    fn move_database_files_to_backup(
        &self,
        backup_base: &Path,
    ) -> Result<Vec<(PathBuf, PathBuf)>, StoreError> {
        let mut moved: Vec<(PathBuf, PathBuf)> = Vec::new();
        for suffix in ["", "-wal", "-shm"] {
            let original = PathBuf::from(format!("{}{suffix}", self.path.display()));
            if !original.exists() {
                continue;
            }
            let backup = PathBuf::from(format!("{}{suffix}", backup_base.display()));
            let _ = fs::remove_file(&backup);
            if let Err(error) = fs::rename(&original, &backup) {
                for (original, backup) in moved.iter().rev() {
                    if backup.exists() {
                        let _ = fs::rename(backup, original);
                    }
                }
                return Err(StoreError::Io(error));
            }
            moved.push((original, backup));
        }
        Ok(moved)
    }

    fn cleanup_database_recovery_artifacts(&self) {
        let Some(parent) = self.path.parent() else {
            return;
        };
        let Some(name) = self.path.file_name().and_then(|name| name.to_str()) else {
            return;
        };
        let Ok(entries) = fs::read_dir(parent) else {
            return;
        };
        let mut backup_groups = std::collections::HashMap::<String, std::time::SystemTime>::new();
        for entry in entries.filter_map(Result::ok) {
            let file_name = entry.file_name().to_string_lossy().to_string();
            if file_name.starts_with(&format!("{name}.rebuild-")) {
                let _ = fs::remove_file(entry.path());
                continue;
            }
            let Some(rest) = file_name.strip_prefix(&format!("{name}.corrupt-")) else {
                continue;
            };
            let group = rest
                .strip_suffix("-wal")
                .or_else(|| rest.strip_suffix("-shm"))
                .unwrap_or(rest);
            let modified = entry
                .metadata()
                .and_then(|metadata| metadata.modified())
                .unwrap_or(std::time::UNIX_EPOCH);
            backup_groups
                .entry(group.to_string())
                .and_modify(|current| *current = (*current).max(modified))
                .or_insert(modified);
        }
        let mut groups = backup_groups.into_iter().collect::<Vec<_>>();
        groups.sort_by_key(|item| std::cmp::Reverse(item.1));
        for (group, _) in groups.into_iter().skip(3) {
            for suffix in ["", "-wal", "-shm"] {
                let _ = fs::remove_file(parent.join(format!("{name}.corrupt-{group}{suffix}")));
            }
        }
    }

    fn recovery_circuit_path(&self) -> PathBuf {
        PathBuf::from(format!("{}.recovery-state.json", self.path.display()))
    }

    fn recent_recovery_failures(&self) -> Vec<i64> {
        let Ok(raw) = fs::read(self.recovery_circuit_path()) else {
            return Vec::new();
        };
        let Ok(state) = serde_json::from_slice::<RecoveryCircuitState>(&raw) else {
            return Vec::new();
        };
        let cutoff = Utc::now()
            .timestamp_millis()
            .saturating_sub(RECOVERY_CIRCUIT_WINDOW_MS);
        state
            .failures
            .into_iter()
            .filter(|timestamp| *timestamp >= cutoff)
            .collect()
    }

    fn assert_recovery_circuit_closed(&self) -> Result<(), StoreError> {
        if self.recent_recovery_failures().len() >= RECOVERY_CIRCUIT_LIMIT {
            return Err(StoreError::Io(std::io::Error::other(format!(
                "SQLite recovery circuit is open for {}: too many failed recovery attempts within {}ms",
                self.path.display(),
                RECOVERY_CIRCUIT_WINDOW_MS,
            ))));
        }
        Ok(())
    }

    fn record_recovery_failure_best_effort(&self) {
        let state_path = self.recovery_circuit_path();
        let temporary = PathBuf::from(format!(
            "{}.tmp-{}-{}",
            state_path.display(),
            std::process::id(),
            &uuid::Uuid::new_v4().simple().to_string()[..6],
        ));
        let mut failures = self.recent_recovery_failures();
        failures.push(Utc::now().timestamp_millis());
        let result = (|| -> Result<(), std::io::Error> {
            let mut options = fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = options.open(&temporary)?;
            serde_json::to_writer(&mut file, &RecoveryCircuitState { failures })
                .map_err(std::io::Error::other)?;
            file.sync_all()?;
            drop(file);
            fs::rename(&temporary, state_path)
        })();
        if result.is_err() {
            let _ = fs::remove_file(temporary);
        }
    }

    fn clear_recovery_failures_best_effort(&self) {
        match fs::remove_file(self.recovery_circuit_path()) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => {}
        }
    }
}

fn copy_readable_rows(
    source: &Connection,
    target: &Connection,
    table: &str,
    desired_columns: &[&str],
) -> Result<usize, StoreError> {
    let quoted_table = quote_identifier(table);
    let available = {
        let mut statement = source.prepare(&format!("PRAGMA table_info({quoted_table})"))?;
        statement
            .query_map([], |row| row.get::<_, String>(1))?
            .collect::<Result<std::collections::HashSet<_>, _>>()?
    };
    let selected = desired_columns
        .iter()
        .copied()
        .filter(|column| available.contains(*column))
        .collect::<Vec<_>>();
    if selected.is_empty() {
        return Ok(0);
    }
    let columns = selected
        .iter()
        .map(|column| quote_identifier(column))
        .collect::<Vec<_>>()
        .join(", ");
    let placeholders = (1..=selected.len())
        .map(|index| format!("?{index}"))
        .collect::<Vec<_>>()
        .join(", ");
    let mut read = source.prepare(&format!("SELECT {columns} FROM {quoted_table} NOT INDEXED"))?;
    let mut insert = target.prepare(&format!(
        "INSERT OR IGNORE INTO {quoted_table} ({columns}) VALUES ({placeholders})"
    ))?;
    let mut rows = read.query([])?;
    let mut copied = 0_usize;
    while let Some(row) = rows.next()? {
        let values = (0..selected.len())
            .map(|index| row.get::<_, rusqlite::types::Value>(index))
            .collect::<Result<Vec<_>, _>>()?;
        if insert.execute(params_from_iter(values)).is_ok() {
            copied = copied.saturating_add(1);
        }
    }
    Ok(copied)
}

fn quote_identifier(identifier: &str) -> String {
    format!("\"{}\"", identifier.replace('"', "\"\""))
}

fn remove_database_file_set(base: &Path) {
    for suffix in ["", "-wal", "-shm"] {
        let _ = fs::remove_file(PathBuf::from(format!("{}{suffix}", base.display())));
    }
}

fn initialize_schema(connection: &Connection) -> Result<(), rusqlite::Error> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS extension_metadata(key TEXT PRIMARY KEY,value TEXT NOT NULL);
         CREATE TABLE IF NOT EXISTS sessions(id TEXT PRIMARY KEY,project TEXT NOT NULL,cwd TEXT NOT NULL,source TEXT NOT NULL DEFAULT 'cli',parent_session_id TEXT,title TEXT,started_at TEXT NOT NULL,ended_at TEXT,message_count INTEGER DEFAULT 0);
         CREATE TABLE IF NOT EXISTS session_files(path TEXT PRIMARY KEY,session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,size INTEGER NOT NULL,mtime_ms INTEGER NOT NULL,indexed_at TEXT NOT NULL);
         CREATE TABLE IF NOT EXISTS messages(id TEXT PRIMARY KEY,session_id TEXT NOT NULL REFERENCES sessions(id),seq INTEGER NOT NULL DEFAULT 0,role TEXT NOT NULL CHECK(role IN ('user','assistant','system','tool')),content TEXT NOT NULL,timestamp TEXT NOT NULL,tool_calls TEXT,tool_name TEXT,tool_call_id TEXT,tool_args TEXT);
         CREATE TABLE IF NOT EXISTS memories(id INTEGER PRIMARY KEY AUTOINCREMENT,project TEXT,target TEXT NOT NULL CHECK(target IN ('memory','user','failure')),category TEXT CHECK(category IN ('failure','correction','insight','preference','convention','tool-quirk')),content TEXT NOT NULL,failure_reason TEXT,tool_state TEXT,corrected_to TEXT,created DATE NOT NULL,last_referenced DATE NOT NULL);",
    )?;
    ensure_legacy_columns(connection)?;
    migrate_legacy_memory_target_constraint(connection)?;
    migrate_messages_v5(connection)?;
    ensure_schema(connection)?;
    migrate_fts_tokenizer(connection)?;
    connection.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    Ok(())
}

fn ensure_schema(connection: &Connection) -> Result<(), rusqlite::Error> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS extension_metadata(key TEXT PRIMARY KEY,value TEXT NOT NULL);
         CREATE TABLE IF NOT EXISTS sessions(id TEXT PRIMARY KEY,project TEXT NOT NULL,cwd TEXT NOT NULL,source TEXT NOT NULL DEFAULT 'cli',parent_session_id TEXT,title TEXT,started_at TEXT NOT NULL,ended_at TEXT,message_count INTEGER DEFAULT 0);
         CREATE TABLE IF NOT EXISTS session_files(path TEXT PRIMARY KEY,session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,size INTEGER NOT NULL,mtime_ms INTEGER NOT NULL,indexed_at TEXT NOT NULL);
         CREATE TABLE IF NOT EXISTS messages(id TEXT PRIMARY KEY,session_id TEXT NOT NULL REFERENCES sessions(id),seq INTEGER NOT NULL DEFAULT 0,role TEXT NOT NULL CHECK(role IN ('user','assistant','system','tool')),content TEXT NOT NULL,timestamp TEXT NOT NULL,tool_calls TEXT,tool_name TEXT,tool_call_id TEXT,tool_args TEXT);
         CREATE TABLE IF NOT EXISTS memories(id INTEGER PRIMARY KEY AUTOINCREMENT,project TEXT,target TEXT NOT NULL CHECK(target IN ('memory','user','failure')),category TEXT CHECK(category IN ('failure','correction','insight','preference','convention','tool-quirk')),content TEXT NOT NULL,failure_reason TEXT,tool_state TEXT,corrected_to TEXT,created DATE NOT NULL,last_referenced DATE NOT NULL);
         CREATE INDEX IF NOT EXISTS idx_messages_session_id ON messages(session_id);
         CREATE INDEX IF NOT EXISTS idx_messages_session_seq ON messages(session_id, seq);
         CREATE INDEX IF NOT EXISTS idx_messages_timestamp ON messages(timestamp);
         CREATE INDEX IF NOT EXISTS idx_memories_project ON memories(project);
         CREATE INDEX IF NOT EXISTS idx_memories_target ON memories(target);
         CREATE INDEX IF NOT EXISTS idx_memories_category ON memories(category);
         CREATE INDEX IF NOT EXISTS idx_sessions_project ON sessions(project);
         CREATE INDEX IF NOT EXISTS idx_sessions_source ON sessions(source);
         CREATE INDEX IF NOT EXISTS idx_sessions_parent ON sessions(parent_session_id);
         CREATE INDEX IF NOT EXISTS idx_sessions_started_at ON sessions(started_at);
         CREATE INDEX IF NOT EXISTS idx_session_files_session_id ON session_files(session_id);",
    )?;
    if !table_exists(connection, "message_fts")? {
        create_fts(
            connection,
            "message_fts",
            "messages",
            "content,tool_calls,tool_args",
            "rowid",
        )?;
    }
    if !table_exists(connection, "memory_fts")? {
        create_fts(connection, "memory_fts", "memories", "content", "id")?;
    }
    connection.execute_batch(
        "CREATE TRIGGER IF NOT EXISTS messages_ai AFTER INSERT ON messages BEGIN INSERT INTO message_fts(rowid,content,tool_calls,tool_args) VALUES(new.rowid,new.content,new.tool_calls,new.tool_args); END;
         CREATE TRIGGER IF NOT EXISTS messages_ad AFTER DELETE ON messages BEGIN INSERT INTO message_fts(message_fts,rowid,content,tool_calls,tool_args) VALUES('delete',old.rowid,old.content,old.tool_calls,old.tool_args); END;
         CREATE TRIGGER IF NOT EXISTS messages_au AFTER UPDATE ON messages BEGIN INSERT INTO message_fts(message_fts,rowid,content,tool_calls,tool_args) VALUES('delete',old.rowid,old.content,old.tool_calls,old.tool_args); INSERT INTO message_fts(rowid,content,tool_calls,tool_args) VALUES(new.rowid,new.content,new.tool_calls,new.tool_args); END;
         CREATE TRIGGER IF NOT EXISTS memories_ai AFTER INSERT ON memories BEGIN INSERT INTO memory_fts(rowid,content) VALUES(new.id,new.content); END;
         CREATE TRIGGER IF NOT EXISTS memories_ad AFTER DELETE ON memories BEGIN INSERT INTO memory_fts(memory_fts,rowid,content) VALUES('delete',old.id,old.content); END;
         CREATE TRIGGER IF NOT EXISTS memories_au AFTER UPDATE ON memories BEGIN INSERT INTO memory_fts(memory_fts,rowid,content) VALUES('delete',old.id,old.content); INSERT INTO memory_fts(rowid,content) VALUES(new.id,new.content); END;",
    )?;
    Ok(())
}

fn table_exists(connection: &Connection, table: &str) -> Result<bool, rusqlite::Error> {
    Ok(connection
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1",
            params![table],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

fn create_fts(
    connection: &Connection,
    table: &str,
    content_table: &str,
    column: &str,
    rowid: &str,
) -> Result<(), rusqlite::Error> {
    connection.execute_batch(&format!(
        "CREATE VIRTUAL TABLE {table} USING fts5({column},content='{content_table}',content_rowid='{rowid}',tokenize='trigram')"
    ))?;
    Ok(())
}

fn column_names(
    connection: &Connection,
    table: &str,
) -> Result<std::collections::HashSet<String>, rusqlite::Error> {
    let mut statement = connection.prepare(&format!("PRAGMA table_info(\"{table}\")"))?;
    statement
        .query_map([], |row| row.get::<_, String>(1))?
        .collect()
}

fn ensure_legacy_columns(connection: &Connection) -> Result<(), rusqlite::Error> {
    let memories = column_names(connection, "memories")?;
    for (name, kind) in [
        ("project", "TEXT"),
        ("category", "TEXT"),
        ("failure_reason", "TEXT"),
        ("tool_state", "TEXT"),
        ("corrected_to", "TEXT"),
    ] {
        if !memories.contains(name) {
            connection.execute_batch(&format!("ALTER TABLE memories ADD COLUMN {name} {kind}"))?;
        }
    }
    let sessions = column_names(connection, "sessions")?;
    if !sessions.contains("project") {
        connection.execute_batch("ALTER TABLE sessions ADD COLUMN project TEXT")?;
    }
    if !sessions.contains("source") {
        connection
            .execute_batch("ALTER TABLE sessions ADD COLUMN source TEXT NOT NULL DEFAULT 'cli'")?;
    }
    if !sessions.contains("parent_session_id") {
        connection.execute_batch("ALTER TABLE sessions ADD COLUMN parent_session_id TEXT")?;
    }
    if !sessions.contains("title") {
        connection.execute_batch("ALTER TABLE sessions ADD COLUMN title TEXT")?;
    }
    let missing = {
        let mut statement = connection
            .prepare("SELECT id,cwd FROM sessions WHERE project IS NULL OR trim(project)='' ")?;
        statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<Result<Vec<_>, _>>()?
    };
    for (id, cwd) in missing {
        let project = Path::new(&cwd)
            .file_name()
            .and_then(|value| value.to_str())
            .filter(|value| !value.is_empty())
            .unwrap_or("unknown");
        connection.execute(
            "UPDATE sessions SET project=?1 WHERE id=?2",
            params![project, id],
        )?;
    }
    Ok(())
}

fn migrate_legacy_memory_target_constraint(connection: &Connection) -> Result<(), rusqlite::Error> {
    let sql = connection
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type='table' AND name='memories'",
            [],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .unwrap_or_default();
    let squashed = sql
        .to_ascii_lowercase()
        .chars()
        .filter(|character| !character.is_whitespace())
        .collect::<String>();
    if !squashed.contains("targettextnotnullcheck(targetin('memory','user'))") {
        return Ok(());
    }
    connection.execute_batch(
        "PRAGMA foreign_keys=OFF;
         DROP TRIGGER IF EXISTS memories_ai;
         DROP TRIGGER IF EXISTS memories_ad;
         DROP TRIGGER IF EXISTS memories_au;
         DROP TABLE IF EXISTS memory_fts;
         BEGIN IMMEDIATE;
         CREATE TABLE memories_new(
           id INTEGER PRIMARY KEY AUTOINCREMENT,
           project TEXT,
           target TEXT NOT NULL CHECK(target IN ('memory','user','failure')),
           category TEXT CHECK(category IN ('failure','correction','insight','preference','convention','tool-quirk')),
           content TEXT NOT NULL,
           failure_reason TEXT,
           tool_state TEXT,
           corrected_to TEXT,
           created DATE NOT NULL,
           last_referenced DATE NOT NULL
         );
         INSERT INTO memories_new(id,project,target,category,content,failure_reason,tool_state,corrected_to,created,last_referenced)
         SELECT id,project,target,category,content,failure_reason,tool_state,corrected_to,created,last_referenced FROM memories;
         DROP TABLE memories;
         ALTER TABLE memories_new RENAME TO memories;
         COMMIT;
         PRAGMA foreign_keys=ON;",
    )?;
    Ok(())
}

fn migrate_messages_v5(connection: &Connection) -> Result<(), rusqlite::Error> {
    let sql = connection
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type='table' AND name='messages'",
            [],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .unwrap_or_default();
    let squashed = sql
        .to_ascii_lowercase()
        .chars()
        .filter(|character| !character.is_whitespace())
        .collect::<String>();
    let columns = column_names(connection, "messages")?;
    let has_tool_role = squashed.contains("'tool'");
    let has_v5_columns = columns.contains("seq")
        && columns.contains("tool_name")
        && columns.contains("tool_call_id")
        && columns.contains("tool_args");
    if has_tool_role && has_v5_columns {
        return Ok(());
    }
    let seq_expr = if columns.contains("seq") {
        "seq"
    } else {
        "ROW_NUMBER() OVER (PARTITION BY session_id ORDER BY timestamp, rowid) - 1"
    };
    let tool_name_expr = if columns.contains("tool_name") {
        "tool_name"
    } else {
        "NULL"
    };
    let tool_call_id_expr = if columns.contains("tool_call_id") {
        "tool_call_id"
    } else {
        "NULL"
    };
    let tool_args_expr = if columns.contains("tool_args") {
        "tool_args"
    } else {
        "NULL"
    };
    connection.execute_batch(&format!(
        "PRAGMA foreign_keys=OFF;
         DROP TRIGGER IF EXISTS messages_ai;
         DROP TRIGGER IF EXISTS messages_ad;
         DROP TRIGGER IF EXISTS messages_au;
         DROP TABLE IF EXISTS message_fts;
         BEGIN IMMEDIATE;
         CREATE TABLE messages_new(
           id TEXT PRIMARY KEY,
           session_id TEXT NOT NULL REFERENCES sessions(id),
           seq INTEGER NOT NULL DEFAULT 0,
           role TEXT NOT NULL CHECK(role IN ('user','assistant','system','tool')),
           content TEXT NOT NULL,
           timestamp TEXT NOT NULL,
           tool_calls TEXT,
           tool_name TEXT,
           tool_call_id TEXT,
           tool_args TEXT
         );
         INSERT INTO messages_new(id,session_id,seq,role,content,timestamp,tool_calls,tool_name,tool_call_id,tool_args)
         SELECT id,session_id,{seq_expr},role,content,timestamp,tool_calls,{tool_name_expr},{tool_call_id_expr},{tool_args_expr} FROM messages;
         DROP TABLE messages;
         ALTER TABLE messages_new RENAME TO messages;
         COMMIT;
         PRAGMA foreign_keys=ON;"
    ))?;
    Ok(())
}

fn migrate_fts_tokenizer(connection: &Connection) -> Result<(), rusqlite::Error> {
    let uses_trigram = |table: &str, required_substr: &str| -> Result<bool, rusqlite::Error> {
        let sql = connection
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type='table' AND name=?1",
                params![table],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        Ok(sql.is_some_and(|sql| {
            let lowered = sql.to_ascii_lowercase();
            lowered.contains("tokenize='trigram'") && lowered.contains(required_substr)
        }))
    };
    let version = connection
        .query_row(
            "SELECT value FROM extension_metadata WHERE key='fts5_tokenizer_version'",
            [],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    if version.as_deref() == Some("trigram-v2")
        && uses_trigram("message_fts", "tool_args")?
        && uses_trigram("memory_fts", "content")?
    {
        return Ok(());
    }
    connection.execute_batch(
        "BEGIN IMMEDIATE;
         DROP TRIGGER IF EXISTS messages_ai;
         DROP TRIGGER IF EXISTS messages_ad;
         DROP TRIGGER IF EXISTS messages_au;
         DROP TRIGGER IF EXISTS memories_ai;
         DROP TRIGGER IF EXISTS memories_ad;
         DROP TRIGGER IF EXISTS memories_au;
         DROP TABLE IF EXISTS message_fts;
         DROP TABLE IF EXISTS memory_fts;
         CREATE VIRTUAL TABLE message_fts USING fts5(content,tool_calls,tool_args,content='messages',content_rowid='rowid',tokenize='trigram');
         CREATE VIRTUAL TABLE memory_fts USING fts5(content,content='memories',content_rowid='id',tokenize='trigram');
         INSERT INTO message_fts(message_fts) VALUES('rebuild');
         INSERT INTO memory_fts(memory_fts) VALUES('rebuild');
         CREATE TRIGGER messages_ai AFTER INSERT ON messages BEGIN INSERT INTO message_fts(rowid,content,tool_calls,tool_args) VALUES(new.rowid,new.content,new.tool_calls,new.tool_args); END;
         CREATE TRIGGER messages_ad AFTER DELETE ON messages BEGIN INSERT INTO message_fts(message_fts,rowid,content,tool_calls,tool_args) VALUES('delete',old.rowid,old.content,old.tool_calls,old.tool_args); END;
         CREATE TRIGGER messages_au AFTER UPDATE ON messages BEGIN INSERT INTO message_fts(message_fts,rowid,content,tool_calls,tool_args) VALUES('delete',old.rowid,old.content,old.tool_calls,old.tool_args); INSERT INTO message_fts(rowid,content,tool_calls,tool_args) VALUES(new.rowid,new.content,new.tool_calls,new.tool_args); END;
         CREATE TRIGGER memories_ai AFTER INSERT ON memories BEGIN INSERT INTO memory_fts(rowid,content) VALUES(new.id,new.content); END;
         CREATE TRIGGER memories_ad AFTER DELETE ON memories BEGIN INSERT INTO memory_fts(memory_fts,rowid,content) VALUES('delete',old.id,old.content); END;
         CREATE TRIGGER memories_au AFTER UPDATE ON memories BEGIN INSERT INTO memory_fts(memory_fts,rowid,content) VALUES('delete',old.id,old.content); INSERT INTO memory_fts(rowid,content) VALUES(new.id,new.content); END;
         INSERT INTO extension_metadata(key,value) VALUES('fts5_tokenizer_version','trigram-v2') ON CONFLICT(key) DO UPDATE SET value=excluded.value;
         COMMIT;",
    )?;
    Ok(())
}

pub(crate) fn collect_terms(query: &str) -> Vec<String> {
    let mut terms = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    for character in query.trim().chars() {
        match character {
            '"' => {
                if quoted && !current.is_empty() {
                    terms.push(std::mem::take(&mut current));
                }
                quoted = !quoted;
            }
            character if character.is_whitespace() && !quoted => {
                if !current.is_empty() {
                    let value = std::mem::take(&mut current);
                    if !matches!(
                        value.to_ascii_lowercase().as_str(),
                        "and" | "or" | "not" | "near"
                    ) {
                        terms.push(value);
                    }
                }
            }
            _ => current.push(character),
        }
    }
    if !current.is_empty()
        && !matches!(
            current.to_ascii_lowercase().as_str(),
            "and" | "or" | "not" | "near"
        )
    {
        terms.push(current);
    }
    terms
}

pub(crate) fn normalize_fts_query(query: &str, force_natural: bool) -> String {
    if !force_natural && has_explicit_operator(query) {
        return query.trim().to_string();
    }
    quote_terms(&collect_terms(query), " ")
}

pub(crate) fn quote_terms(terms: &[String], separator: &str) -> String {
    terms
        .iter()
        .map(|term| format!("\"{}\"", term.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(separator)
}

pub(crate) fn has_explicit_operator(query: &str) -> bool {
    query
        .split_whitespace()
        .any(|value| matches!(value, "OR" | "AND" | "NOT" | "NEAR"))
}

pub(crate) fn is_short_cjk_literal(query: &str) -> bool {
    let trimmed = query.trim();
    let count = trimmed.chars().count();
    (1..=2).contains(&count)
        && trimmed
            .chars()
            .all(|character| ('\u{2e80}'..='\u{9fff}').contains(&character))
}

pub(crate) fn escape_like(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

pub(crate) fn is_fts_error(error: &rusqlite::Error) -> bool {
    error.to_string().to_ascii_lowercase().contains("fts5")
        || error
            .to_string()
            .to_ascii_lowercase()
            .contains("unterminated string")
}

fn database_is_corrupt(error: &rusqlite::Error) -> bool {
    if matches!(
        error,
        rusqlite::Error::SqliteFailure(code, _)
            if matches!(
                code.code,
                rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase
            )
    ) {
        return true;
    }
    let message = error.to_string().to_ascii_lowercase();
    message.contains("database disk image is malformed")
        || message.contains("file is not a database")
        || message.contains("database schema is corrupt")
        || message.contains("malformed database schema")
        || message.contains("btreeinitpage")
        || message.contains("sqlite_corrupt")
        || message.contains("sqlite_notadb")
        || message.contains("quick_check failed")
}

pub(crate) fn iso(milliseconds: i64) -> String {
    DateTime::<Utc>::from_timestamp_millis(milliseconds)
        .unwrap_or(DateTime::<Utc>::UNIX_EPOCH)
        .to_rfc3339()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::SearchIndex;

    fn index_at(path: PathBuf) -> Result<SearchIndex, StoreError> {
        SearchIndex::new(path, Vec::new())
    }

    #[test]
    fn database_instances_for_the_same_index_serialize_writes() {
        let directory = tempfile::tempdir().expect("temp directory");
        let path = directory.path().join("sessions.db");
        let first = SqliteEngine::new(path.clone(), Vec::new()).expect("first database");
        let second = SqliteEngine::new(path, Vec::new()).expect("second database");

        assert!(Arc::ptr_eq(&first.write_gate, &second.write_gate));
    }

    fn insert_recovery_fixture(path: &Path) {
        let connection = Connection::open(path).expect("open recovery fixture");
        connection
            .execute(
                "INSERT INTO sessions(id,project,cwd,started_at,message_count) VALUES(?1,?2,?3,?4,?5)",
                params!["recover-session", "recover-project", "/work/recover", "2026-05-03T00:00:00Z", 50],
            )
            .expect("insert session");
        for index in 0..50 {
            connection
                .execute(
                    "INSERT INTO messages(id,session_id,role,content,timestamp) VALUES(?1,?2,?3,?4,?5)",
                    params![
                        format!("recover-msg-{index}"),
                        "recover-session",
                        if index % 2 == 0 { "user" } else { "assistant" },
                        format!("message {index}"),
                        format!("2026-05-03T00:{index:02}:00Z"),
                    ],
                )
                .expect("insert message");
        }
        connection
            .execute(
                "INSERT INTO memories(project,target,content,created,last_referenced) VALUES(NULL,'memory','recoverable memory','2026-05-03','2026-05-03')",
                [],
            )
            .expect("insert memory");
        connection
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .expect("checkpoint fixture");
    }

    fn corrupt_recoverable_index_page(path: &Path, index: &str) {
        use std::io::{Read as _, Seek as _, SeekFrom, Write as _};

        let connection = Connection::open(path).expect("open fixture for dbstat");
        let page_size = connection
            .query_row("PRAGMA page_size", [], |row| row.get(0))
            .map(|value: i64| u64::try_from(value).expect("positive page size"))
            .expect("read page size");
        let page = connection
            .query_row(
                "SELECT pageno FROM dbstat WHERE name=?1 AND pagetype IN ('internal','leaf') ORDER BY pageno ASC LIMIT 1",
                params![index],
                |row| row.get(0),
            )
            .map(|value: i64| u64::try_from(value).expect("positive page number"))
            .expect("find index page");
        drop(connection);
        assert!(page > 1, "must not corrupt the SQLite header page");

        let mut file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .expect("open database bytes");
        file.seek(SeekFrom::Start((page - 1) * page_size))
            .expect("seek to index page");
        let mut bytes = [0_u8; 16];
        file.read_exact(&mut bytes).expect("read index bytes");
        for byte in &mut bytes {
            *byte ^= 0xff;
        }
        file.seek(SeekFrom::Start((page - 1) * page_size))
            .expect("seek back to index page");
        file.write_all(&bytes).expect("corrupt index bytes");
        file.sync_all().expect("sync corruption");
    }

    #[test]
    fn query_normalization_preserves_explicit_operators_and_broadens_plain_text() {
        assert_eq!(
            normalize_fts_query("alpha beta", false),
            "\"alpha\" \"beta\""
        );
        assert_eq!(normalize_fts_query("alpha OR beta", false), "alpha OR beta");
        assert_eq!(
            quote_terms(&collect_terms("alpha beta"), " OR "),
            "\"alpha\" OR \"beta\""
        );
    }

    #[cfg(unix)]
    #[test]
    fn database_file_symlink_is_preserved() {
        use std::os::unix::fs::symlink;

        let directory = tempfile::tempdir().expect("temp directory");
        let target = directory.path().join("actual.db");
        index_at(target.clone()).expect("create target database");
        let alias = directory.path().join("sessions.db");
        symlink(&target, &alias).expect("create database symlink");

        let database = index_at(alias.clone()).expect("open through symlink");
        assert_eq!(database.indexed_memory_count().expect("count memories"), 0);
        assert!(
            fs::symlink_metadata(alias)
                .expect("read alias metadata")
                .file_type()
                .is_symlink()
        );
    }

    #[cfg(unix)]
    #[test]
    fn dangling_relative_database_symlink_is_preserved_and_materialized() {
        use std::os::unix::fs::symlink;

        let directory = tempfile::tempdir().expect("temp directory");
        let nested = directory.path().join("nested");
        fs::create_dir(&nested).expect("create target directory");
        let alias = directory.path().join("sessions.db");
        symlink("nested/actual.db", &alias).expect("create dangling database symlink");

        index_at(alias.clone()).expect("open dangling database symlink");
        assert!(nested.join("actual.db").is_file());
        assert!(
            fs::symlink_metadata(alias)
                .expect("read alias metadata")
                .file_type()
                .is_symlink()
        );
    }

    #[cfg(unix)]
    #[test]
    fn database_symlink_loop_is_rejected() {
        use std::os::unix::fs::symlink;

        let directory = tempfile::tempdir().expect("temp directory");
        let first = directory.path().join("first.db");
        let second = directory.path().join("second.db");
        symlink("second.db", &first).expect("first link");
        symlink("first.db", &second).expect("second link");

        assert!(index_at(first).is_err());
    }

    #[test]
    fn unrecoverable_database_is_quarantined_and_recreated() {
        let directory = tempfile::tempdir().expect("temp directory");
        let path = directory.path().join("sessions.db");
        fs::write(&path, "not a sqlite database").expect("write corrupt database");

        let database = index_at(path).expect("recover corrupt database");
        assert_eq!(database.indexed_memory_count().expect("count memories"), 0);
        assert!(
            fs::read_dir(directory.path())
                .expect("list backups")
                .filter_map(Result::ok)
                .any(|entry| entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("sessions.db.corrupt-"))
        );
    }

    #[test]
    fn recoverable_index_corruption_preserves_readable_rows() {
        let directory = tempfile::tempdir().expect("temp directory");
        let path = directory.path().join("sessions.db");
        index_at(path.clone()).expect("create database");
        insert_recovery_fixture(&path);
        corrupt_recoverable_index_page(&path, "idx_messages_timestamp");

        let database = index_at(path).expect("rebuild corrupt database");
        assert_eq!(database.indexed_memory_count().expect("count memories"), 1);
        let stats = database.session_stats().expect("read recovered stats");
        assert_eq!(stats.total_sessions, 1);
        assert_eq!(stats.total_messages, 50);
        assert!(
            fs::read_dir(directory.path())
                .expect("list backups")
                .filter_map(Result::ok)
                .any(|entry| entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("sessions.db.corrupt-"))
        );
    }

    #[test]
    fn recovery_circuit_uses_recent_failures_and_ignores_legacy_attempt_shape() {
        let directory = tempfile::tempdir().expect("temp directory");
        let engine = SqliteEngine {
            path: directory.path().join("sessions.db"),
            session_roots: Vec::new(),
            write_gate: Arc::new(Mutex::new(())),
        };
        let state_path = engine.recovery_circuit_path();
        fs::write(&state_path, r#"{"attempts":99}"#).expect("write legacy state");
        assert!(engine.assert_recovery_circuit_closed().is_ok());

        let now = Utc::now().timestamp_millis();
        fs::write(
            &state_path,
            serde_json::to_vec(&RecoveryCircuitState {
                failures: vec![now, now, now],
            })
            .expect("serialize state"),
        )
        .expect("write state");
        let error = engine
            .assert_recovery_circuit_closed()
            .expect_err("three recent failures open the circuit");
        assert!(error.to_string().contains("recovery circuit is open"));

        engine.clear_recovery_failures_best_effort();
        assert!(!state_path.exists());
    }

    #[test]
    fn v4_database_migrates_cleanly_to_v5_with_tool_role_seq_and_trigram_v2() {
        let directory = tempfile::tempdir().expect("temp directory");
        let path = directory.path().join("sessions.db");
        {
            let conn = Connection::open(&path).expect("open v4 fixture");
            conn.execute_batch(
                "CREATE TABLE extension_metadata(key TEXT PRIMARY KEY,value TEXT NOT NULL);
                 CREATE TABLE sessions(id TEXT PRIMARY KEY,project TEXT NOT NULL,cwd TEXT NOT NULL,started_at TEXT NOT NULL,ended_at TEXT,message_count INTEGER DEFAULT 0);
                 CREATE TABLE session_files(path TEXT PRIMARY KEY,session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,size INTEGER NOT NULL,mtime_ms INTEGER NOT NULL,indexed_at TEXT NOT NULL);
                 CREATE TABLE messages(id TEXT PRIMARY KEY,session_id TEXT NOT NULL REFERENCES sessions(id),role TEXT NOT NULL CHECK(role IN ('user','assistant','system')),content TEXT NOT NULL,timestamp TEXT NOT NULL,tool_calls TEXT);
                 CREATE TABLE memories(id INTEGER PRIMARY KEY AUTOINCREMENT,project TEXT,target TEXT NOT NULL CHECK(target IN ('memory','user','failure')),category TEXT CHECK(category IN ('failure','correction','insight','preference','convention','tool-quirk')),content TEXT NOT NULL,failure_reason TEXT,tool_state TEXT,corrected_to TEXT,created DATE NOT NULL,last_referenced DATE NOT NULL);
                 CREATE VIRTUAL TABLE message_fts USING fts5(content,content='messages',content_rowid='rowid',tokenize='trigram');
                 CREATE VIRTUAL TABLE memory_fts USING fts5(content,content='memories',content_rowid='id',tokenize='trigram');
                 INSERT INTO extension_metadata(key,value) VALUES('fts5_tokenizer_version','trigram-v1');
                 INSERT INTO sessions(id,project,cwd,started_at,message_count) VALUES('v4-sess','demo','/work/demo','2026-04-01T10:00:00Z',2);
                 INSERT INTO messages(id,session_id,role,content,timestamp,tool_calls) VALUES('m-0','v4-sess','user','How do we migrate SQLite?','2026-04-01T10:00:01Z',NULL);
                 INSERT INTO messages(id,session_id,role,content,timestamp,tool_calls) VALUES('m-1','v4-sess','assistant','Use atomic table rebuild.','2026-04-01T10:00:02Z','[\"read\"]');
                 INSERT INTO message_fts(message_fts) VALUES('rebuild');
                 PRAGMA user_version = 4;",
            )
            .expect("seed v4 database");
        }

        let engine = SqliteEngine::new(path, Vec::new()).expect("migrate v4 -> v5");
        let conn = engine.open().expect("open migrated database");
        let user_version: i64 = conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .expect("user_version");
        assert_eq!(user_version, 5);
        let tokenizer_version: String = conn
            .query_row(
                "SELECT value FROM extension_metadata WHERE key='fts5_tokenizer_version'",
                [],
                |row| row.get(0),
            )
            .expect("tokenizer version");
        assert_eq!(tokenizer_version, "trigram-v2");

        let source: String = conn
            .query_row(
                "SELECT source FROM sessions WHERE id='v4-sess'",
                [],
                |row| row.get(0),
            )
            .expect("default source");
        assert_eq!(source, "cli");

        let seqs: Vec<(String, i64)> = {
            let mut stmt = conn
                .prepare("SELECT id,seq FROM messages WHERE session_id='v4-sess' ORDER BY seq ASC")
                .expect("prepare seq query");
            stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                .expect("query seqs")
                .collect::<Result<Vec<_>, _>>()
                .expect("collect seqs")
        };
        assert_eq!(seqs, vec![("m-0".to_string(), 0), ("m-1".to_string(), 1)]);

        // Confirm tool role and tool_args are accepted and indexed in message_fts.
        conn.execute(
            "INSERT INTO messages(id,session_id,seq,role,content,timestamp,tool_name,tool_call_id,tool_args)
             VALUES('m-2','v4-sess',2,'tool','migration succeeded','2026-04-01T10:00:03Z','bash','tc-1','bash({\"cmd\":\"sqlite3\"})')",
            [],
        )
        .expect("insert tool message into migrated v5 table");
        let tool_hits: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM message_fts WHERE message_fts MATCH '\"sqlite3\"'",
                [],
                |row| row.get(0),
            )
            .expect("fts query tool_args");
        assert_eq!(tool_hits, 1);
    }
}
