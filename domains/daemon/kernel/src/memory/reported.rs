use chrono::{DateTime, Utc};
use pi_plugin::channel::OutboundLevel;
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};

use crate::inbox::pairing::require_non_empty;
use crate::outbox::{OutboxRecord, clean_opt_string};
use crate::storage::classify_sqlite_error;
use crate::{DaemonError, DaemonStore};

/// 48-hour anti-nag retention window for the rolling notification ledger.
pub const NOTIFICATION_LEDGER_WINDOW_MS: i64 = 48 * 60 * 60 * 1_000;

/// Strict byte ceiling (<1,000 tokens) for [`recent_notifications_prompt`].
pub const MAX_RECENT_NOTIFICATIONS_PROMPT_BYTES: usize = 3_500;

const NOTIFICATION_LOG_PRUNE_AGE_MS: i64 = 7 * 24 * 60 * 60 * 1_000;

/// Structured progress note persisted across discrete Sleep-Wake runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskCheckpoint {
    pub scope_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting_for: Option<String>,
    pub updated_at_ms: i64,
}

impl TaskCheckpoint {
    pub fn for_workspace(
        workspace: impl Into<String>,
        summary: impl Into<String>,
        waiting_for: Option<String>,
        updated_at_ms: i64,
    ) -> Self {
        let ws = workspace.into();
        Self {
            scope_key: ws.clone(),
            workspace: Some(ws),
            summary: summary.into(),
            waiting_for,
            updated_at_ms,
        }
    }

    pub fn global(
        summary: impl Into<String>,
        waiting_for: Option<String>,
        updated_at_ms: i64,
    ) -> Self {
        Self {
            scope_key: "global".to_owned(),
            workspace: None,
            summary: summary.into(),
            waiting_for,
            updated_at_ms,
        }
    }
}

#[derive(Debug)]
struct NotificationLedgerEntry {
    topic_key: Option<String>,
    level: OutboundLevel,
    title: Option<String>,
    summary: String,
    created_at_ms: i64,
}

pub fn save_task_checkpoint(
    store: &DaemonStore,
    checkpoint: &TaskCheckpoint,
) -> Result<(), DaemonError> {
    let scope_key = require_non_empty(&checkpoint.scope_key, "checkpoint.scope_key")?;
    let summary = require_non_empty(&checkpoint.summary, "checkpoint.summary")?;
    let workspace = clean_opt_string(checkpoint.workspace.clone());
    let waiting_for = clean_opt_string(checkpoint.waiting_for.clone());

    store.with_immediate_tx(|tx| {
        tx.execute(
            "INSERT INTO task_checkpoints (
                scope_key, workspace, summary, waiting_for, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(scope_key) DO UPDATE SET
                 workspace = excluded.workspace,
                 summary = excluded.summary,
                 waiting_for = excluded.waiting_for,
                 updated_at_ms = excluded.updated_at_ms",
            params![
                scope_key,
                workspace,
                summary,
                waiting_for,
                checkpoint.updated_at_ms
            ],
        )
        .map_err(classify_sqlite_error)?;
        Ok(())
    })
}

pub fn load_task_checkpoint(
    store: &DaemonStore,
    workspace: Option<&str>,
) -> Result<Option<TaskCheckpoint>, DaemonError> {
    let ws = workspace.map(str::trim).filter(|s| !s.is_empty());
    store.with_conn(|conn| load_task_checkpoint_in_conn(conn, ws))
}

pub fn clear_task_checkpoint(store: &DaemonStore, scope_key: &str) -> Result<bool, DaemonError> {
    let scope_key = require_non_empty(scope_key, "checkpoint.scope_key")?;
    store.with_immediate_tx(|tx| {
        let deleted = if scope_key == "global" {
            tx.execute(
                "DELETE FROM task_checkpoints WHERE scope_key = 'global' OR workspace IS NULL",
                [],
            )
        } else {
            tx.execute(
                "DELETE FROM task_checkpoints WHERE scope_key = ?1 OR workspace = ?1",
                params![scope_key],
            )
        }
        .map_err(classify_sqlite_error)?;
        Ok(deleted > 0)
    })
}

pub fn recent_notifications_prompt(
    store: &DaemonStore,
    workspace: Option<&str>,
    since_ms: i64,
) -> Option<String> {
    let ws = workspace.map(str::trim).filter(|s| !s.is_empty());
    let (checkpoint, entries) = store
        .with_conn(|conn| {
            let cp = match load_task_checkpoint_in_conn(conn, ws)? {
                Some(found) => Some(found),
                None if ws.is_some() => load_task_checkpoint_in_conn(conn, None)?,
                None => None,
            };
            let logs = query_recent_notification_logs(conn, ws, since_ms)?;
            Ok((cp, logs))
        })
        .ok()?;

    if checkpoint.is_none() && entries.is_empty() {
        return None;
    }

    const HARD_CAP: usize = MAX_RECENT_NOTIFICATIONS_PROMPT_BYTES - 1;

    let mut prompt = String::from(
        "## Recent Outbox Context (48h Anti-Nag)\n\
         If current findings match an already-notified topic below with no severity escalation, \
         do NOT call `outbox_send` again; finish silently.",
    );

    if let Some(cp) = checkpoint {
        prompt.push_str("\n\n### Task Checkpoint\n- Summary: ");
        prompt.push_str(&single_line_truncated(&cp.summary, 600));
        if let Some(waiting) = cp.waiting_for.as_deref() {
            prompt.push_str("\n- Waiting for: ");
            prompt.push_str(&single_line_truncated(waiting, 300));
        }
    }

    if !entries.is_empty() {
        let section_header = "\n\n### Sent Notifications (last 48h)\n";
        if prompt.len() + section_header.len() < HARD_CAP {
            prompt.push_str(section_header);
            let base_len = prompt.len();

            // `entries` are ordered newest -> oldest (`created_at_ms DESC, seq DESC`).
            let formatted_newest_first: Vec<String> = entries
                .iter()
                .map(format_notification_ledger_line)
                .collect();

            let mut kept_newest_first: Vec<&str> = Vec::new();
            let mut kept_bytes = 0_usize;
            let total_entries = formatted_newest_first.len();

            for (idx, line) in formatted_newest_first.iter().enumerate() {
                let remaining_older = total_entries.saturating_sub(idx + 1);
                let omitted_notice_bytes = if remaining_older > 0 {
                    format!("- (... {remaining_older} older notifications omitted ...)\n").len()
                } else {
                    0
                };
                if base_len + kept_bytes + line.len() + omitted_notice_bytes <= HARD_CAP {
                    kept_newest_first.push(line.as_str());
                    kept_bytes += line.len();
                } else {
                    break;
                }
            }

            let omitted_count = total_entries.saturating_sub(kept_newest_first.len());
            if omitted_count > 0 {
                let notice = format!("- (... {omitted_count} older notifications omitted ...)\n");
                if prompt.len() + notice.len() <= HARD_CAP {
                    prompt.push_str(&notice);
                }
            }
            for line in kept_newest_first.into_iter().rev() {
                if prompt.len() + line.len() <= HARD_CAP {
                    prompt.push_str(line);
                }
            }
        }
    }

    truncate_utf8_in_place(&mut prompt, HARD_CAP);
    Some(prompt)
}

pub(crate) fn should_record_in_notification_ledger(record: &OutboxRecord) -> bool {
    matches!(
        record.level,
        OutboundLevel::Urgent | OutboundLevel::Digest | OutboundLevel::ApprovalRequest
    ) || record.topic_key.is_some()
}

pub(crate) fn insert_notification_log_in_tx(
    tx: &Transaction<'_>,
    record: &OutboxRecord,
    now_ms: i64,
) -> Result<(), DaemonError> {
    let prune_before_ms = now_ms.saturating_sub(NOTIFICATION_LOG_PRUNE_AGE_MS);
    tx.execute(
        "DELETE FROM notification_log WHERE created_at_ms < ?1",
        params![prune_before_ms],
    )
    .map_err(classify_sqlite_error)?;

    let level_json = serde_json::to_string(&record.level).map_err(|error| {
        DaemonError::FatalStorage(format!("failed to serialize OutboundLevel: {error}"))
    })?;
    let summary = single_line_truncated(&record.body, 240);

    tx.execute(
        "INSERT OR REPLACE INTO notification_log (
            delivery_id, workspace, topic_key, level, title, summary, created_at_ms
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            record.delivery_id,
            record.workspace,
            record.topic_key,
            level_json,
            record.title,
            summary,
            record.created_at_ms
        ],
    )
    .map_err(classify_sqlite_error)?;
    Ok(())
}

pub(crate) fn delete_notification_log_for_delivery_in_tx(
    tx: &Transaction<'_>,
    delivery_id: &str,
) -> Result<(), DaemonError> {
    tx.execute(
        "DELETE FROM notification_log
         WHERE delivery_id = ?1
            OR delivery_id IN (
                SELECT delivery_id
                FROM outbox_items
                WHERE merged_into_delivery_id = ?1
            )",
        params![delivery_id],
    )
    .map_err(classify_sqlite_error)?;
    Ok(())
}

fn load_task_checkpoint_in_conn(
    conn: &Connection,
    workspace: Option<&str>,
) -> Result<Option<TaskCheckpoint>, DaemonError> {
    let mapper = |row: &rusqlite::Row<'_>| {
        Ok(TaskCheckpoint {
            scope_key: row.get(0)?,
            workspace: row.get(1)?,
            summary: row.get(2)?,
            waiting_for: row.get(3)?,
            updated_at_ms: row.get(4)?,
        })
    };

    match workspace {
        Some(ws) => conn
            .query_row(
                "SELECT scope_key, workspace, summary, waiting_for, updated_at_ms
                 FROM task_checkpoints
                 WHERE workspace = ?1 OR scope_key = ?1
                 ORDER BY updated_at_ms DESC
                 LIMIT 1",
                params![ws],
                mapper,
            )
            .optional()
            .map_err(classify_sqlite_error),
        None => conn
            .query_row(
                "SELECT scope_key, workspace, summary, waiting_for, updated_at_ms
                 FROM task_checkpoints
                 WHERE workspace IS NULL OR scope_key = 'global'
                 ORDER BY updated_at_ms DESC
                 LIMIT 1",
                [],
                mapper,
            )
            .optional()
            .map_err(classify_sqlite_error),
    }
}

fn query_recent_notification_logs(
    conn: &Connection,
    workspace: Option<&str>,
    since_ms: i64,
) -> Result<Vec<NotificationLedgerEntry>, DaemonError> {
    let mut entries = Vec::new();
    match workspace {
        Some(ws) => {
            let mut stmt = conn
                .prepare(
                    "SELECT topic_key, level, title, summary, created_at_ms
                     FROM notification_log
                     WHERE workspace = ?1 AND created_at_ms >= ?2
                     ORDER BY created_at_ms DESC, seq DESC",
                )
                .map_err(classify_sqlite_error)?;
            let mut rows = stmt
                .query(params![ws, since_ms])
                .map_err(classify_sqlite_error)?;
            while let Some(row) = rows.next().map_err(classify_sqlite_error)? {
                entries.push(decode_notification_ledger_row(row)?);
            }
        }
        None => {
            let mut stmt = conn
                .prepare(
                    "SELECT topic_key, level, title, summary, created_at_ms
                     FROM notification_log
                     WHERE created_at_ms >= ?1
                     ORDER BY created_at_ms DESC, seq DESC",
                )
                .map_err(classify_sqlite_error)?;
            let mut rows = stmt
                .query(params![since_ms])
                .map_err(classify_sqlite_error)?;
            while let Some(row) = rows.next().map_err(classify_sqlite_error)? {
                entries.push(decode_notification_ledger_row(row)?);
            }
        }
    }
    Ok(entries)
}

fn decode_notification_ledger_row(
    row: &rusqlite::Row<'_>,
) -> Result<NotificationLedgerEntry, DaemonError> {
    let topic_key: Option<String> = row.get(0).map_err(classify_sqlite_error)?;
    let level_json: String = row.get(1).map_err(classify_sqlite_error)?;
    let title: Option<String> = row.get(2).map_err(classify_sqlite_error)?;
    let summary: String = row.get(3).map_err(classify_sqlite_error)?;
    let created_at_ms: i64 = row.get(4).map_err(classify_sqlite_error)?;
    let level: OutboundLevel = serde_json::from_str(&level_json).map_err(|error| {
        DaemonError::FatalStorage(format!("corrupt notification_log.level: {error}"))
    })?;
    Ok(NotificationLedgerEntry {
        topic_key,
        level,
        title,
        summary,
        created_at_ms,
    })
}

fn format_notification_ledger_line(entry: &NotificationLedgerEntry) -> String {
    let ts = DateTime::<Utc>::from_timestamp_millis(entry.created_at_ms)
        .map(|dt| dt.format("%Y-%m-%d %H:%MZ").to_string())
        .unwrap_or_else(|| entry.created_at_ms.to_string());
    let level_label = match entry.level {
        OutboundLevel::Urgent => "urgent",
        OutboundLevel::Digest => "digest",
        OutboundLevel::ApprovalRequest => "approval",
        OutboundLevel::DirectReply => "reply",
        OutboundLevel::Progress => "progress",
    };
    let topic_segment = match entry.topic_key.as_deref() {
        Some(topic) => format!(" topic={}", single_line_truncated(topic, 64)),
        None => String::new(),
    };
    let title_segment = match entry.title.as_deref() {
        Some(title) => format!(" ({})", single_line_truncated(title, 64)),
        None => String::new(),
    };
    let summary = single_line_truncated(&entry.summary, 160);
    format!("- [{ts}] [{level_label}]{topic_segment}{title_segment}: {summary}\n")
}

fn single_line_truncated(text: &str, max_bytes: usize) -> String {
    let mut collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.len() > max_bytes {
        let ellipsis = "...";
        let budget = max_bytes.saturating_sub(ellipsis.len());
        truncate_utf8_in_place(&mut collapsed, budget);
        collapsed.push_str(ellipsis);
    }
    collapsed
}

fn truncate_utf8_in_place(text: &mut String, max_bytes: usize) {
    let valid_len = super::truncate_utf8_at_char_boundary(text, max_bytes).len();
    text.truncate(valid_len);
}
