use chrono::{DateTime, Duration as ChronoDuration, NaiveDateTime, NaiveTime, TimeZone, Utc};
use chrono_tz::Tz;
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};

use crate::DaemonError;
use crate::storage::classify_sqlite_error;

const QUIET_HOURS_META_KEY: &str = "quiet_hours_config";

/// Personal Quiet Hours configuration (e.g. `23:00–08:30 Asia/Shanghai`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuietHoursConfig {
    pub enabled: bool,
    /// 24-hour `HH:MM` start time in `timezone` (e.g. `"23:00"`).
    pub start_hm: String,
    /// 24-hour `HH:MM` end time in `timezone` (e.g. `"08:30"`).
    pub end_hm: String,
    /// IANA timezone identifier (e.g. `"Asia/Shanghai"`).
    pub timezone: String,
}

impl QuietHoursConfig {
    pub fn new(
        start_hm: impl Into<String>,
        end_hm: impl Into<String>,
        timezone: impl Into<String>,
    ) -> Result<Self, DaemonError> {
        let cfg = Self {
            enabled: true,
            start_hm: start_hm.into().trim().to_owned(),
            end_hm: end_hm.into().trim().to_owned(),
            timezone: timezone.into().trim().to_owned(),
        };
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn disabled() -> Self {
        Self {
            enabled: false,
            start_hm: "23:00".to_owned(),
            end_hm: "08:30".to_owned(),
            timezone: "UTC".to_owned(),
        }
    }

    pub fn validate(&self) -> Result<(), DaemonError> {
        let start = parse_hm(&self.start_hm, "quiet_hours.start_hm")?;
        let end = parse_hm(&self.end_hm, "quiet_hours.end_hm")?;
        let _tz = parse_timezone(&self.timezone)?;
        if self.enabled && start == end {
            return Err(DaemonError::InvalidInput(
                "quiet_hours start_hm and end_hm must not be identical when enabled".to_owned(),
            ));
        }
        Ok(())
    }

    /// If `now_ms` falls within the active Quiet Hours window, returns `Some(window_end_ms)`.
    pub fn active_window_end_ms(&self, now_ms: i64) -> Result<Option<i64>, DaemonError> {
        if !self.enabled {
            return Ok(None);
        }
        let start = parse_hm(&self.start_hm, "quiet_hours.start_hm")?;
        let end = parse_hm(&self.end_hm, "quiet_hours.end_hm")?;
        if start == end {
            return Ok(None);
        }
        let tz = parse_timezone(&self.timezone)?;
        let utc_now = DateTime::<Utc>::from_timestamp_millis(now_ms).ok_or_else(|| {
            DaemonError::InvalidInput(format!("timestamp out of range: {now_ms}"))
        })?;
        let local_now = utc_now.with_timezone(&tz);
        let local_time = local_now.time();
        let local_date = local_now.date_naive();

        let end_date = if start < end {
            if local_time >= start && local_time < end {
                Some(local_date)
            } else {
                None
            }
        } else if local_time >= start {
            Some(local_date.succ_opt().ok_or_else(|| {
                DaemonError::InvalidInput("quiet_hours end date overflow".to_owned())
            })?)
        } else if local_time < end {
            Some(local_date)
        } else {
            None
        };

        let Some(target_date) = end_date else {
            return Ok(None);
        };

        let naive_end = NaiveDateTime::new(target_date, end);
        let resolved_end = resolve_local_datetime_earliest(tz, naive_end)?;
        Ok(Some(resolved_end.timestamp_millis().max(now_ms + 1)))
    }
}

pub(crate) fn set_quiet_hours_in_tx(
    tx: &Transaction<'_>,
    config: &QuietHoursConfig,
    now_ms: i64,
) -> Result<(), DaemonError> {
    config.validate()?;
    let json = serde_json::to_string(config).map_err(|error| {
        DaemonError::FatalStorage(format!("failed to serialize QuietHoursConfig: {error}"))
    })?;
    tx.execute(
        "INSERT INTO daemon_meta (key, value_json, updated_at_ms)
         VALUES (?1, ?2, ?3)
         ON CONFLICT(key) DO UPDATE SET
             value_json = excluded.value_json,
             updated_at_ms = excluded.updated_at_ms",
        params![QUIET_HOURS_META_KEY, json, now_ms],
    )
    .map_err(classify_sqlite_error)?;
    Ok(())
}

pub(crate) fn quiet_hours_in_conn(conn: &Connection) -> Result<QuietHoursConfig, DaemonError> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT value_json FROM daemon_meta WHERE key = ?1",
            params![QUIET_HOURS_META_KEY],
            |row| row.get(0),
        )
        .optional()
        .map_err(classify_sqlite_error)?;
    match raw {
        Some(json) => serde_json::from_str(&json).map_err(|error| {
            DaemonError::FatalStorage(format!(
                "corrupt quiet_hours_config JSON in daemon_meta: {error}"
            ))
        }),
        None => Ok(QuietHoursConfig::disabled()),
    }
}

fn parse_hm(raw: &str, field_name: &str) -> Result<NaiveTime, DaemonError> {
    let trimmed = raw.trim();
    let Some((h_str, m_str)) = trimmed.split_once(':') else {
        return Err(DaemonError::InvalidInput(format!(
            "{field_name} must be in HH:MM 24-hour format (got {trimmed:?})"
        )));
    };
    if h_str.len() != 2
        || m_str.len() != 2
        || !h_str.bytes().all(|b| b.is_ascii_digit())
        || !m_str.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(DaemonError::InvalidInput(format!(
            "{field_name} must be in two-digit HH:MM 24-hour format (got {trimmed:?})"
        )));
    }
    let hour: u32 = h_str.parse().map_err(|_| {
        DaemonError::InvalidInput(format!("invalid hour in {field_name}: {trimmed:?}"))
    })?;
    let min: u32 = m_str.parse().map_err(|_| {
        DaemonError::InvalidInput(format!("invalid minute in {field_name}: {trimmed:?}"))
    })?;
    NaiveTime::from_hms_opt(hour, min, 0).ok_or_else(|| {
        DaemonError::InvalidInput(format!("{field_name} out of 24-hour range: {trimmed:?}"))
    })
}

fn parse_timezone(raw: &str) -> Result<Tz, DaemonError> {
    raw.trim().parse::<Tz>().map_err(|error| {
        DaemonError::InvalidInput(format!("invalid IANA timezone {raw:?}: {error}"))
    })
}

fn resolve_local_datetime_earliest(
    tz: Tz,
    naive: NaiveDateTime,
) -> Result<DateTime<Tz>, DaemonError> {
    for minute_offset in 0..=180_i64 {
        let candidate = naive + ChronoDuration::minutes(minute_offset);
        if let Some(resolved) = tz.from_local_datetime(&candidate).earliest() {
            return Ok(resolved);
        }
    }
    Err(DaemonError::InvalidInput(format!(
        "could not resolve local time {naive} in timezone {tz}"
    )))
}
