use std::collections::BTreeMap;
use std::sync::RwLock;

#[derive(Debug, Clone, PartialEq)]
pub struct SpendEvent {
    pub timestamp_ms: i64,
    pub provider_id: String,
    pub model_id: String,
    pub is_subscription: bool,
    pub session_id: Option<String>,
    pub run_id: Option<String>,
    pub origin: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub cost_usd: f64,
    pub cost_from_provider: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CalibrationEntry {
    pub timestamp_ms: i64,
    pub scope_key: String,
    pub cycle_start_ms: i64,
    pub delta_usd: f64,
    pub note: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProviderOriginBreakdown {
    pub provider_id: String,
    pub origin: String,
    pub is_subscription: bool,
    pub calls: u64,
    pub cost_usd: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AlertKind {
    WarnCycle,
    WarnWindow,
    BlockedCycle,
    BlockedWindow,
    Expired,
}

impl AlertKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::WarnCycle => "warn_cycle",
            Self::WarnWindow => "warn_window",
            Self::BlockedCycle => "blocked_cycle",
            Self::BlockedWindow => "blocked_window",
            Self::Expired => "expired",
        }
    }
}

pub trait BudgetStore: Send + Sync {
    fn record_spend(&self, event: &SpendEvent) -> Result<(), String>;
    fn sum_spend(
        &self,
        provider: Option<&str>,
        start_ms: i64,
        end_exclusive_ms: i64,
    ) -> Result<f64, String>;
    fn record_calibration(&self, entry: &CalibrationEntry) -> Result<(), String>;
    fn sum_calibrations(&self, scope_key: &str, cycle_start_ms: i64) -> Result<f64, String>;
    fn breakdown(
        &self,
        start_ms: i64,
        end_exclusive_ms: i64,
    ) -> Result<Vec<ProviderOriginBreakdown>, String>;
    fn try_fire_alert_latch(
        &self,
        scope_key: &str,
        cycle_start_ms: i64,
        kind: AlertKind,
        now_ms: i64,
        limit_usd: f64,
    ) -> Result<bool, String>;
    fn clear_alert_latches_below(
        &self,
        scope_key: &str,
        cycle_start_ms: i64,
        kind: AlertKind,
        current_spend: f64,
        threshold_usd: f64,
    ) -> Result<(), String>;
}

/// Degraded store used when `budget.db` cannot be opened or is corrupted so pre-flight checks fail closed.
#[derive(Debug, Clone)]
pub struct FailingBudgetStore {
    reason: String,
}

impl FailingBudgetStore {
    pub fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
        }
    }
}

impl BudgetStore for FailingBudgetStore {
    fn record_spend(&self, _event: &SpendEvent) -> Result<(), String> {
        Err(self.reason.clone())
    }
    fn sum_spend(&self, _: Option<&str>, _: i64, _: i64) -> Result<f64, String> {
        Err(self.reason.clone())
    }
    fn record_calibration(&self, _: &CalibrationEntry) -> Result<(), String> {
        Err(self.reason.clone())
    }
    fn sum_calibrations(&self, _: &str, _: i64) -> Result<f64, String> {
        Err(self.reason.clone())
    }
    fn breakdown(&self, _: i64, _: i64) -> Result<Vec<ProviderOriginBreakdown>, String> {
        Err(self.reason.clone())
    }
    fn try_fire_alert_latch(
        &self,
        _: &str,
        _: i64,
        _: AlertKind,
        _: i64,
        _: f64,
    ) -> Result<bool, String> {
        Err(self.reason.clone())
    }
    fn clear_alert_latches_below(
        &self,
        _: &str,
        _: i64,
        _: AlertKind,
        _: f64,
        _: f64,
    ) -> Result<(), String> {
        Err(self.reason.clone())
    }
}

#[derive(Default)]
struct InMemoryState {
    events: Vec<SpendEvent>,
    calibrations: Vec<CalibrationEntry>,
    latches: BTreeMap<(String, i64, AlertKind), (i64, f64)>,
}

#[derive(Default)]
pub struct InMemoryBudgetStore {
    state: RwLock<InMemoryState>,
}

impl InMemoryBudgetStore {
    pub fn new() -> Self {
        Self::default()
    }
}

impl BudgetStore for InMemoryBudgetStore {
    fn record_spend(&self, event: &SpendEvent) -> Result<(), String> {
        self.state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .events
            .push(event.clone());
        Ok(())
    }

    fn sum_spend(
        &self,
        provider: Option<&str>,
        start_ms: i64,
        end_exclusive_ms: i64,
    ) -> Result<f64, String> {
        let guard = self
            .state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let sum = guard
            .events
            .iter()
            .filter(|e| e.timestamp_ms >= start_ms && e.timestamp_ms < end_exclusive_ms)
            .filter(|e| match provider {
                Some(id) => e.provider_id == id,
                None => !e.is_subscription,
            })
            .map(|e| e.cost_usd)
            .fold(0.0_f64, |acc, v| acc + v);
        Ok(if sum == 0.0 { 0.0 } else { sum })
    }

    fn record_calibration(&self, entry: &CalibrationEntry) -> Result<(), String> {
        self.state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .calibrations
            .push(entry.clone());
        Ok(())
    }

    fn sum_calibrations(&self, scope_key: &str, cycle_start_ms: i64) -> Result<f64, String> {
        let guard = self
            .state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let sum = guard
            .calibrations
            .iter()
            .filter(|c| c.scope_key == scope_key && c.cycle_start_ms == cycle_start_ms)
            .map(|c| c.delta_usd)
            .fold(0.0_f64, |acc, v| acc + v);
        Ok(if sum == 0.0 { 0.0 } else { sum })
    }

    fn breakdown(
        &self,
        start_ms: i64,
        end_exclusive_ms: i64,
    ) -> Result<Vec<ProviderOriginBreakdown>, String> {
        let guard = self
            .state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut map: BTreeMap<(String, String, bool), (u64, f64)> = BTreeMap::new();
        for ev in guard
            .events
            .iter()
            .filter(|e| e.timestamp_ms >= start_ms && e.timestamp_ms < end_exclusive_ms)
        {
            let entry = map
                .entry((
                    ev.provider_id.clone(),
                    ev.origin.clone(),
                    ev.is_subscription,
                ))
                .or_insert((0, 0.0));
            entry.0 += 1;
            entry.1 += ev.cost_usd;
        }
        Ok(map
            .into_iter()
            .map(
                |((provider_id, origin, is_subscription), (calls, cost_usd))| {
                    ProviderOriginBreakdown {
                        provider_id,
                        origin,
                        is_subscription,
                        calls,
                        cost_usd,
                    }
                },
            )
            .collect())
    }

    fn try_fire_alert_latch(
        &self,
        scope_key: &str,
        cycle_start_ms: i64,
        kind: AlertKind,
        now_ms: i64,
        limit_usd: f64,
    ) -> Result<bool, String> {
        let mut guard = self
            .state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let key = (scope_key.to_string(), cycle_start_ms, kind);
        if let Some((_, prev_limit)) = guard.latches.get(&key)
            && *prev_limit >= limit_usd
        {
            return Ok(false);
        }
        guard.latches.insert(key, (now_ms, limit_usd));
        Ok(true)
    }

    fn clear_alert_latches_below(
        &self,
        scope_key: &str,
        cycle_start_ms: i64,
        kind: AlertKind,
        current_spend: f64,
        threshold_usd: f64,
    ) -> Result<(), String> {
        if current_spend < threshold_usd {
            let mut guard = self
                .state
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard
                .latches
                .remove(&(scope_key.to_string(), cycle_start_ms, kind));
        }
        Ok(())
    }
}

#[cfg(feature = "sqlite")]
pub struct SqliteBudgetStore {
    path: std::path::PathBuf,
    conn: std::sync::Mutex<rusqlite::Connection>,
}

#[cfg(feature = "sqlite")]
const SCHEMA_SQL: &str = "
CREATE TABLE IF NOT EXISTS schema_meta (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
INSERT OR IGNORE INTO schema_meta (key, value) VALUES ('schema_version', '1');

CREATE TABLE IF NOT EXISTS spend_events (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    timestamp_ms INTEGER NOT NULL,
    provider_id TEXT NOT NULL,
    model_id TEXT NOT NULL,
    is_subscription INTEGER NOT NULL DEFAULT 0,
    session_id TEXT,
    run_id TEXT,
    origin TEXT NOT NULL,
    input_tokens INTEGER NOT NULL,
    output_tokens INTEGER NOT NULL,
    cache_read_tokens INTEGER NOT NULL,
    cache_write_tokens INTEGER NOT NULL,
    cost_usd REAL NOT NULL,
    cost_from_provider INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_spend_events_ts
    ON spend_events (is_subscription, timestamp_ms);
CREATE INDEX IF NOT EXISTS idx_spend_events_provider_ts
    ON spend_events (provider_id, timestamp_ms);

CREATE TABLE IF NOT EXISTS calibrations (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    timestamp_ms INTEGER NOT NULL,
    scope_key TEXT NOT NULL,
    cycle_start_ms INTEGER NOT NULL,
    delta_usd REAL NOT NULL,
    note TEXT
);
CREATE INDEX IF NOT EXISTS idx_calibrations_scope_cycle
    ON calibrations (scope_key, cycle_start_ms);

CREATE TABLE IF NOT EXISTS alert_latches (
    scope_key TEXT NOT NULL,
    cycle_start_ms INTEGER NOT NULL,
    alert_kind TEXT NOT NULL,
    fired_at_ms INTEGER NOT NULL,
    limit_usd REAL NOT NULL,
    PRIMARY KEY (scope_key, cycle_start_ms, alert_kind)
);
";

#[cfg(feature = "sqlite")]
fn clamp_u64_to_i64(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

#[cfg(feature = "sqlite")]
impl SqliteBudgetStore {
    pub fn open(path: impl Into<std::path::PathBuf>) -> Result<Self, String> {
        let path = path.into();
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent).map_err(|err| {
                format!(
                    "failed to create ledger directory {}: {err}",
                    parent.display()
                )
            })?;
        }
        #[cfg(unix)]
        if !path.exists() {
            use std::os::unix::fs::OpenOptionsExt;
            let _ = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(false)
                .mode(0o600)
                .open(&path);
        }
        let conn = rusqlite::Connection::open(&path)
            .map_err(|err| format!("failed to open budget ledger {}: {err}", path.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).map_err(
                |err| format!("failed to secure permissions on {}: {err}", path.display()),
            )?;
        }
        conn.busy_timeout(std::time::Duration::from_millis(5_000))
            .map_err(|err| format!("failed to configure SQLite busy_timeout: {err}"))?;
        conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL;")
            .map_err(|err| format!("failed to configure SQLite WAL mode: {err}"))?;
        conn.execute_batch(SCHEMA_SQL)
            .map_err(|err| format!("failed to initialize budget ledger schema: {err}"))?;
        Ok(Self {
            path,
            conn: std::sync::Mutex::new(conn),
        })
    }

    pub fn path(&self) -> &std::path::Path {
        &self.path
    }
}

#[cfg(feature = "sqlite")]
impl BudgetStore for SqliteBudgetStore {
    fn record_spend(&self, event: &SpendEvent) -> Result<(), String> {
        let mut conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|err| format!("failed to begin spend transaction: {err}"))?;
        tx.execute(
            "INSERT INTO spend_events (
                timestamp_ms, provider_id, model_id, is_subscription, session_id, run_id,
                origin, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens,
                cost_usd, cost_from_provider
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
            rusqlite::params![
                event.timestamp_ms,
                event.provider_id,
                event.model_id,
                i32::from(event.is_subscription),
                event.session_id,
                event.run_id,
                event.origin,
                clamp_u64_to_i64(event.input_tokens),
                clamp_u64_to_i64(event.output_tokens),
                clamp_u64_to_i64(event.cache_read_tokens),
                clamp_u64_to_i64(event.cache_write_tokens),
                event.cost_usd,
                i32::from(event.cost_from_provider),
            ],
        )
        .map_err(|err| format!("failed to insert spend event: {err}"))?;
        tx.commit()
            .map_err(|err| format!("failed to commit spend event: {err}"))
    }

    fn sum_spend(
        &self,
        provider: Option<&str>,
        start_ms: i64,
        end_exclusive_ms: i64,
    ) -> Result<f64, String> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let sum: f64 = match provider {
            Some(provider_id) => conn
                .query_row(
                    "SELECT COALESCE(SUM(cost_usd), 0.0) FROM spend_events
                     WHERE provider_id = ?1 AND timestamp_ms >= ?2 AND timestamp_ms < ?3",
                    rusqlite::params![provider_id, start_ms, end_exclusive_ms],
                    |row| row.get(0),
                )
                .map_err(|err| format!("failed to query provider spend: {err}"))?,
            None => conn
                .query_row(
                    "SELECT COALESCE(SUM(cost_usd), 0.0) FROM spend_events
                     WHERE is_subscription = 0 AND timestamp_ms >= ?1 AND timestamp_ms < ?2",
                    rusqlite::params![start_ms, end_exclusive_ms],
                    |row| row.get(0),
                )
                .map_err(|err| format!("failed to query global spend: {err}"))?,
        };
        Ok(sum)
    }

    fn record_calibration(&self, entry: &CalibrationEntry) -> Result<(), String> {
        let mut conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|err| format!("failed to begin calibration transaction: {err}"))?;
        tx.execute(
            "INSERT INTO calibrations (timestamp_ms, scope_key, cycle_start_ms, delta_usd, note)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            rusqlite::params![
                entry.timestamp_ms,
                entry.scope_key,
                entry.cycle_start_ms,
                entry.delta_usd,
                entry.note,
            ],
        )
        .map_err(|err| format!("failed to insert calibration: {err}"))?;
        tx.commit()
            .map_err(|err| format!("failed to commit calibration: {err}"))
    }

    fn sum_calibrations(&self, scope_key: &str, cycle_start_ms: i64) -> Result<f64, String> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        conn.query_row(
            "SELECT COALESCE(SUM(delta_usd), 0.0) FROM calibrations
             WHERE scope_key = ?1 AND cycle_start_ms = ?2",
            rusqlite::params![scope_key, cycle_start_ms],
            |row| row.get(0),
        )
        .map_err(|err| format!("failed to query calibrations: {err}"))
    }

    fn breakdown(
        &self,
        start_ms: i64,
        end_exclusive_ms: i64,
    ) -> Result<Vec<ProviderOriginBreakdown>, String> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut stmt = conn
            .prepare(
                "SELECT provider_id, origin, is_subscription, COUNT(*), COALESCE(SUM(cost_usd), 0.0)
                 FROM spend_events
                 WHERE timestamp_ms >= ?1 AND timestamp_ms < ?2
                 GROUP BY provider_id, origin, is_subscription
                 ORDER BY provider_id ASC, origin ASC, is_subscription ASC",
            )
            .map_err(|err| format!("failed to prepare breakdown query: {err}"))?;
        let rows = stmt
            .query_map(rusqlite::params![start_ms, end_exclusive_ms], |row| {
                let count: i64 = row.get(3)?;
                let sub_int: i32 = row.get(2)?;
                Ok(ProviderOriginBreakdown {
                    provider_id: row.get(0)?,
                    origin: row.get(1)?,
                    is_subscription: sub_int != 0,
                    calls: u64::try_from(count.max(0)).unwrap_or(0),
                    cost_usd: row.get(4)?,
                })
            })
            .map_err(|err| format!("failed to execute breakdown query: {err}"))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|err| format!("failed to decode breakdown row: {err}"))?);
        }
        Ok(out)
    }

    fn try_fire_alert_latch(
        &self,
        scope_key: &str,
        cycle_start_ms: i64,
        kind: AlertKind,
        now_ms: i64,
        limit_usd: f64,
    ) -> Result<bool, String> {
        let mut conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|err| format!("failed to begin alert latch transaction: {err}"))?;
        let inserted = tx
            .execute(
                "INSERT OR IGNORE INTO alert_latches
                 (scope_key, cycle_start_ms, alert_kind, fired_at_ms, limit_usd)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                rusqlite::params![scope_key, cycle_start_ms, kind.as_str(), now_ms, limit_usd],
            )
            .map_err(|err| format!("failed to insert alert latch: {err}"))?;
        let fired = if inserted == 1 {
            true
        } else {
            let updated = tx
                .execute(
                    "UPDATE alert_latches
                     SET fired_at_ms = ?4, limit_usd = ?5
                     WHERE scope_key = ?1 AND cycle_start_ms = ?2 AND alert_kind = ?3 AND limit_usd < ?5",
                    rusqlite::params![scope_key, cycle_start_ms, kind.as_str(), now_ms, limit_usd],
                )
                .map_err(|err| format!("failed to update raised alert latch: {err}"))?;
            updated == 1
        };
        tx.commit()
            .map_err(|err| format!("failed to commit alert latch: {err}"))?;
        Ok(fired)
    }

    fn clear_alert_latches_below(
        &self,
        scope_key: &str,
        cycle_start_ms: i64,
        kind: AlertKind,
        current_spend: f64,
        threshold_usd: f64,
    ) -> Result<(), String> {
        if current_spend >= threshold_usd {
            return Ok(());
        }
        let mut conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|err| format!("failed to begin clear latch transaction: {err}"))?;
        tx.execute(
            "DELETE FROM alert_latches
             WHERE scope_key = ?1 AND cycle_start_ms = ?2 AND alert_kind = ?3",
            rusqlite::params![scope_key, cycle_start_ms, kind.as_str()],
        )
        .map_err(|err| format!("failed to clear alert latch: {err}"))?;
        tx.commit()
            .map_err(|err| format!("failed to commit clear latch: {err}"))
    }
}

#[cfg(all(test, feature = "sqlite"))]
mod sqlite_tests {
    use std::sync::Arc;

    use super::*;

    fn sample_event(
        timestamp_ms: i64,
        provider_id: &str,
        is_subscription: bool,
        cost_usd: f64,
    ) -> SpendEvent {
        SpendEvent {
            timestamp_ms,
            provider_id: provider_id.into(),
            model_id: "m1".into(),
            is_subscription,
            session_id: Some("s1".into()),
            run_id: Some("r1".into()),
            origin: "user".into(),
            input_tokens: 100,
            output_tokens: 50,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            cost_usd,
            cost_from_provider: false,
        }
    }

    #[test]
    fn sqlite_store_separates_subscription_from_global_but_counts_explicit_provider() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("budget.db");
        let store = SqliteBudgetStore::open(&db_path).unwrap();

        store
            .record_spend(&sample_event(1_000, "anthropic", true, 5.0))
            .unwrap();
        store
            .record_spend(&sample_event(1_500, "openai", false, 12.0))
            .unwrap();

        assert!((store.sum_spend(None, 0, 2_000).unwrap() - 12.0).abs() < 1e-9);
        assert!((store.sum_spend(Some("anthropic"), 0, 2_000).unwrap() - 5.0).abs() < 1e-9);
        assert!((store.sum_spend(Some("openai"), 0, 2_000).unwrap() - 12.0).abs() < 1e-9);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&db_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn downward_calibration_clamps_cycle_total_at_zero_and_leaves_window_sum_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteBudgetStore::open(dir.path().join("budget.db")).unwrap();

        store
            .record_spend(&sample_event(5_000, "openai", false, 25.0))
            .unwrap();
        store
            .record_calibration(&CalibrationEntry {
                timestamp_ms: 6_000,
                scope_key: "global".into(),
                cycle_start_ms: 0,
                delta_usd: -30.0,
                note: Some("portal sync".into()),
            })
            .unwrap();

        let raw_spend = store.sum_spend(None, 0, 10_000).unwrap();
        let cal = store.sum_calibrations("global", 0).unwrap();
        let effective_cycle = (raw_spend + cal).max(0.0);
        assert_eq!(effective_cycle, 0.0);
        // Sliding window sum [4_000, 10_000) is untouched by cycle calibration.
        assert!((store.sum_spend(None, 4_000, 10_000).unwrap() - 25.0).abs() < 1e-9);
    }

    #[test]
    fn concurrent_sqlite_connections_debit_without_lost_updates() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("budget.db");
        let store_a = Arc::new(SqliteBudgetStore::open(&db_path).unwrap());
        let store_b = Arc::new(SqliteBudgetStore::open(&db_path).unwrap());

        let mut handles = Vec::new();
        for idx in 0..8_usize {
            let store = if idx % 2 == 0 {
                Arc::clone(&store_a)
            } else {
                Arc::clone(&store_b)
            };
            handles.push(std::thread::spawn(move || {
                for step in 0..25_i64 {
                    store
                        .record_spend(&sample_event(1_000 + step, "openai", false, 0.10))
                        .unwrap();
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        let total = store_a.sum_spend(None, 0, 10_000).unwrap();
        assert!((total - 20.0).abs() < 1e-6, "expected 20.0, got {total}");
    }

    #[test]
    fn alert_latch_deduplicates_across_reopen_and_rearms_when_limit_raised() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("budget.db");
        {
            let store = SqliteBudgetStore::open(&db_path).unwrap();
            assert!(
                store
                    .try_fire_alert_latch("global", 1_000, AlertKind::WarnCycle, 2_000, 200.0)
                    .unwrap()
            );
            assert!(
                !store
                    .try_fire_alert_latch("global", 1_000, AlertKind::WarnCycle, 2_500, 200.0)
                    .unwrap()
            );
        }
        let reopened = SqliteBudgetStore::open(&db_path).unwrap();
        assert!(
            !reopened
                .try_fire_alert_latch("global", 1_000, AlertKind::WarnCycle, 3_000, 200.0)
                .unwrap()
        );
        // Limit raised so spend ($165) is now below new warn threshold ($240 = 0.8 * $300).
        reopened
            .clear_alert_latches_below("global", 1_000, AlertKind::WarnCycle, 165.0, 240.0)
            .unwrap();
        assert!(
            reopened
                .try_fire_alert_latch("global", 1_000, AlertKind::WarnCycle, 4_000, 300.0)
                .unwrap()
        );
    }
}
