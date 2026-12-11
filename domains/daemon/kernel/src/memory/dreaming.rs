use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::UNIX_EPOCH;

use pi_plugin::channel::ThreadKey;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::truncate_utf8_at_char_boundary;
use crate::outbox::clean_opt_string;
use crate::storage::classify_sqlite_error;
use crate::{DaemonError, DaemonStore, DurableInbox};

/// Reserved internal channel identifier used by background Dreaming passes.
pub const DREAM_THREAD_CHANNEL: &str = "daemon:dream";

/// Reserved conversation identifier used by background Dreaming passes.
pub const DREAM_THREAD_CONVERSATION: &str = "maintenance";

/// Synthetic timer job identifier reused to schedule Dreaming turns without modifying `InboundKind`.
pub const DREAM_JOB_ID: &str = "__daemon_dream__";

/// Single-turn Dreaming session filename excluded from normal session listings and delta scans.
pub const DREAM_SESSION_FILENAME: &str = "dreaming.jsonl";

/// Default interval between automatic Dreaming runs (24 hours).
pub const DEFAULT_DREAMING_INTERVAL_MS: i64 = 86_400_000;

/// Default minimum idle window after ordinary activity before automatic Dreaming runs (5 minutes).
pub const DEFAULT_DREAMING_MIN_IDLE_MS: i64 = 300_000;

/// Default TTL for pruning stale `task_checkpoints` without an active pending approval (7 days).
pub const DEFAULT_STALE_CHECKPOINT_TTL_MS: i64 = 604_800_000;

/// Default bounded byte cap for incremental `.jsonl` transcript excerpts passed into Dreaming (24 KB).
pub const DEFAULT_MAX_TRANSCRIPT_EXCERPT_BYTES: usize = 24_576;

/// Minimum interval between disk scans for new `.jsonl` activity inside `poll_automatic_due` (60 seconds).
pub const DREAMING_SCAN_THROTTLE_MS: i64 = 60_000;

const MAX_TOOL_RESULT_SUMMARY_BYTES: usize = 600;
const TRUNCATION_NOTICE: &str = "\n... [transcript excerpt truncated]";

/// Returns the reserved internal [`ThreadKey`] used for background Dreaming runs.
pub fn dream_thread_key() -> ThreadKey {
    ThreadKey::new(DREAM_THREAD_CHANNEL, DREAM_THREAD_CONVERSATION)
}

/// Returns `true` if `thread` identifies the reserved internal Dreaming maintenance thread.
pub fn is_dream_thread(thread: &ThreadKey) -> bool {
    thread.channel_id == DREAM_THREAD_CHANNEL
        && thread.conversation_id == DREAM_THREAD_CONVERSATION
        && thread.thread_id.is_none()
}

/// Configuration for the periodic idle Dreaming maintenance pass (`<agent_dir>/channels.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct DreamingConfig {
    pub enabled: bool,
    pub interval_ms: i64,
    pub min_idle_ms: i64,
    pub stale_checkpoint_ttl_ms: i64,
    pub max_transcript_excerpt_bytes: usize,
}

impl Default for DreamingConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            interval_ms: DEFAULT_DREAMING_INTERVAL_MS,
            min_idle_ms: DEFAULT_DREAMING_MIN_IDLE_MS,
            stale_checkpoint_ttl_ms: DEFAULT_STALE_CHECKPOINT_TTL_MS,
            max_transcript_excerpt_bytes: DEFAULT_MAX_TRANSCRIPT_EXCERPT_BYTES,
        }
    }
}

/// Singleton persisted state row from `dreaming_state` in `state.db`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DreamingState {
    pub last_dream_at_ms: i64,
    pub cooldown_until_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_dream_session_id: Option<String>,
    pub last_reviewed_mtime_ms: i64,
    pub last_status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_summary: Option<String>,
}

impl Default for DreamingState {
    fn default() -> Self {
        Self {
            last_dream_at_ms: 0,
            cooldown_until_ms: 0,
            last_dream_session_id: None,
            last_reviewed_mtime_ms: 0,
            last_status: "never".to_owned(),
            last_summary: None,
        }
    }
}

/// Outcome status of a Dreaming pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DreamOutcomeStatus {
    Completed,
    SkippedNoActivity,
    SkippedBudget,
    Failed,
}

impl DreamOutcomeStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::SkippedNoActivity => "skipped_no_activity",
            Self::SkippedBudget => "skipped_budget",
            Self::Failed => "failed",
        }
    }
}

/// Bounded summary of newly modified Pi v4 `.jsonl` sessions since `last_reviewed_mtime_ms`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranscriptDelta {
    pub max_mtime_ms: i64,
    pub session_count: usize,
    pub excerpt: String,
}

/// Loads the singleton [`DreamingState`] row from `state.db`, returning defaults if absent.
pub(crate) fn load_dreaming_state(store: &DaemonStore) -> Result<DreamingState, DaemonError> {
    store.with_conn(|conn| load_dreaming_state_in_conn(conn))
}

fn load_dreaming_state_in_conn(conn: &Connection) -> Result<DreamingState, DaemonError> {
    let row = conn
        .query_row(
            "SELECT last_dream_at_ms, cooldown_until_ms, last_dream_session_id,
                    last_reviewed_mtime_ms, last_status, last_summary
             FROM dreaming_state
             WHERE singleton_id = 1",
            [],
            |row| {
                Ok(DreamingState {
                    last_dream_at_ms: row.get(0)?,
                    cooldown_until_ms: row.get(1)?,
                    last_dream_session_id: row.get(2)?,
                    last_reviewed_mtime_ms: row.get(3)?,
                    last_status: row.get(4)?,
                    last_summary: row.get(5)?,
                })
            },
        )
        .optional()
        .map_err(classify_sqlite_error)?;
    Ok(row.unwrap_or_default())
}

fn upsert_dreaming_state_in_conn(
    conn: &Connection,
    state: &DreamingState,
) -> Result<(), DaemonError> {
    conn.execute(
        "INSERT INTO dreaming_state (
            singleton_id,
            last_dream_at_ms,
            cooldown_until_ms,
            last_dream_session_id,
            last_reviewed_mtime_ms,
            last_status,
            last_summary
         ) VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(singleton_id) DO UPDATE SET
             last_dream_at_ms = excluded.last_dream_at_ms,
             cooldown_until_ms = excluded.cooldown_until_ms,
             last_dream_session_id = excluded.last_dream_session_id,
             last_reviewed_mtime_ms = excluded.last_reviewed_mtime_ms,
             last_status = excluded.last_status,
             last_summary = excluded.last_summary",
        params![
            state.last_dream_at_ms,
            state.cooldown_until_ms,
            state.last_dream_session_id,
            state.last_reviewed_mtime_ms,
            state.last_status,
            state.last_summary,
        ],
    )
    .map_err(classify_sqlite_error)?;
    Ok(())
}

/// 0-token idle scheduler and SQLite state coordinator for periodic Dreaming consolidation.
#[derive(Debug, Clone)]
pub struct DreamingScheduler {
    store: DaemonStore,
    inbox: DurableInbox,
    sessions_dir: PathBuf,
    config: Arc<RwLock<DreamingConfig>>,
    last_scan_ms: Arc<Mutex<Option<i64>>>,
}

impl DreamingScheduler {
    pub fn new(
        store: DaemonStore,
        inbox: DurableInbox,
        sessions_dir: impl Into<PathBuf>,
        config: DreamingConfig,
    ) -> Self {
        Self {
            store,
            inbox,
            sessions_dir: sessions_dir.into(),
            config: Arc::new(RwLock::new(config)),
            last_scan_ms: Arc::new(Mutex::new(None)),
        }
    }

    pub fn with_shared_config(mut self, config: Arc<RwLock<DreamingConfig>>) -> Self {
        self.config = config;
        self
    }

    pub fn config(&self) -> DreamingConfig {
        self.config
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub fn store(&self) -> &DaemonStore {
        &self.store
    }

    pub fn inbox(&self) -> &DurableInbox {
        &self.inbox
    }

    pub fn sessions_dir(&self) -> &Path {
        &self.sessions_dir
    }

    pub fn load_state(&self) -> Result<DreamingState, DaemonError> {
        load_dreaming_state(&self.store)
    }

    pub fn reset_scan_throttle(&self) {
        *self
            .last_scan_ms
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }

    /// Evaluates whether an automatic background Dreaming pass is due without invoking any LLM.
    ///
    /// Enforces `enabled`, `active_runs == 0`, `min_idle_ms`, empty `DurableInbox`,
    /// `cooldown_until_ms`, `interval_ms`, a `60_000 ms` in-memory disk-scan throttle, and at
    /// least one non-`dreaming.jsonl` `.jsonl` session newer than `last_reviewed_mtime_ms` with
    /// at least one user or assistant message entry.
    pub fn poll_automatic_due(
        &self,
        now_ms: i64,
        active_runs: usize,
        last_ordinary_activity_ms: i64,
    ) -> Result<bool, DaemonError> {
        let cfg = self.config();
        if !cfg.enabled || active_runs > 0 {
            return Ok(false);
        }
        if now_ms.saturating_sub(last_ordinary_activity_ms) < cfg.min_idle_ms.max(0) {
            return Ok(false);
        }

        let inbox_counts = self.inbox.queue_counts()?;
        if inbox_counts.pending > 0 || inbox_counts.claimed > 0 {
            return Ok(false);
        }

        let state = self.load_state()?;
        if now_ms < state.cooldown_until_ms {
            return Ok(false);
        }
        if now_ms.saturating_sub(state.last_dream_at_ms) < cfg.interval_ms.max(0) {
            return Ok(false);
        }

        {
            let mut last_scan = self
                .last_scan_ms
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(prev_scan_ms) = *last_scan
                && now_ms >= prev_scan_ms
                && now_ms.saturating_sub(prev_scan_ms) < DREAMING_SCAN_THROTTLE_MS
            {
                return Ok(false);
            }
            *last_scan = Some(now_ms);
        }

        let found = has_incremental_transcripts(&self.sessions_dir, state.last_reviewed_mtime_ms)?;
        if found {
            // Do not leave the scan throttle latched when work is found so an immediate
            // follow-up `poll_idle_dream` under `dream_lock` can re-verify preconditions.
            self.reset_scan_throttle();
        }
        Ok(found)
    }

    /// Records a successfully completed Dreaming run and clears the in-memory scan throttle.
    pub fn record_completed(
        &self,
        now_ms: i64,
        session_id: &str,
        reviewed_mtime_ms: i64,
        summary: Option<&str>,
    ) -> Result<DreamingState, DaemonError> {
        let next = self.store.with_immediate_tx(|tx| {
            let current = load_dreaming_state_in_conn(tx)?;
            let updated = DreamingState {
                last_dream_at_ms: now_ms,
                cooldown_until_ms: 0,
                last_dream_session_id: clean_opt_string(Some(session_id.to_owned())),
                last_reviewed_mtime_ms: current.last_reviewed_mtime_ms.max(reviewed_mtime_ms),
                last_status: DreamOutcomeStatus::Completed.as_str().to_owned(),
                last_summary: clean_opt_string(summary.map(str::to_owned)),
            };
            upsert_dreaming_state_in_conn(tx, &updated)?;
            Ok(updated)
        })?;
        self.reset_scan_throttle();
        Ok(next)
    }

    /// Records a budget-exhausted Dreaming abort, setting
    /// `cooldown_until_ms = now_ms + interval_ms.max(DREAMING_SCAN_THROTTLE_MS)`
    /// while preserving `last_dream_at_ms` and `last_reviewed_mtime_ms`.
    pub fn record_skipped_budget(&self, now_ms: i64) -> Result<DreamingState, DaemonError> {
        let cooldown_ms = self.config().interval_ms.max(DREAMING_SCAN_THROTTLE_MS);
        let next = self.store.with_immediate_tx(|tx| {
            let current = load_dreaming_state_in_conn(tx)?;
            let updated = DreamingState {
                last_dream_at_ms: current.last_dream_at_ms,
                cooldown_until_ms: now_ms.saturating_add(cooldown_ms),
                last_dream_session_id: current.last_dream_session_id,
                last_reviewed_mtime_ms: current.last_reviewed_mtime_ms,
                last_status: DreamOutcomeStatus::SkippedBudget.as_str().to_owned(),
                last_summary: current.last_summary,
            };
            upsert_dreaming_state_in_conn(tx, &updated)?;
            Ok(updated)
        })?;
        self.reset_scan_throttle();
        Ok(next)
    }

    /// Records a failed Dreaming run while preserving `last_dream_at_ms` and `last_reviewed_mtime_ms`.
    pub fn record_failed(
        &self,
        now_ms: i64,
        session_id: Option<&str>,
        error: Option<&str>,
    ) -> Result<DreamingState, DaemonError> {
        let retry_backoff_ms = self.config().min_idle_ms.max(DREAMING_SCAN_THROTTLE_MS);
        let next = self.store.with_immediate_tx(|tx| {
            let current = load_dreaming_state_in_conn(tx)?;
            let updated = DreamingState {
                last_dream_at_ms: current.last_dream_at_ms,
                cooldown_until_ms: now_ms.saturating_add(retry_backoff_ms),
                last_dream_session_id: clean_opt_string(session_id.map(str::to_owned))
                    .or(current.last_dream_session_id),
                last_reviewed_mtime_ms: current.last_reviewed_mtime_ms,
                last_status: DreamOutcomeStatus::Failed.as_str().to_owned(),
                last_summary: clean_opt_string(error.map(str::to_owned)),
            };
            upsert_dreaming_state_in_conn(tx, &updated)?;
            Ok(updated)
        })?;
        self.reset_scan_throttle();
        Ok(next)
    }

    /// Deletes stale `task_checkpoints` older than `stale_checkpoint_ttl_ms` unless an active,
    /// unexpired `pending_approvals` row exists for that workspace (or global scope).
    pub fn prune_stale_checkpoints(&self, now_ms: i64) -> Result<usize, DaemonError> {
        let ttl_ms = self.config().stale_checkpoint_ttl_ms.max(0);
        let Some(cutoff_ms) = now_ms.checked_sub(ttl_ms) else {
            return Ok(0);
        };
        self.store.with_immediate_tx(|tx| {
            let deleted = tx
                .execute(
                    "DELETE FROM task_checkpoints
                     WHERE updated_at_ms < ?1
                       AND NOT EXISTS (
                           SELECT 1
                           FROM pending_approvals AS pa
                           WHERE pa.status = 'pending'
                             AND pa.expires_at_ms > ?2
                             AND (
                                 (
                                     (task_checkpoints.workspace IS NULL OR task_checkpoints.scope_key = 'global')
                                     AND (pa.workspace IS NULL OR pa.workspace = 'global')
                                 )
                                 OR (
                                     (task_checkpoints.workspace IS NOT NULL AND task_checkpoints.scope_key != 'global')
                                     AND (
                                         pa.workspace = task_checkpoints.workspace
                                         OR pa.workspace = task_checkpoints.scope_key
                                     )
                                 )
                             )
                       )",
                    params![cutoff_ms, now_ms],
                )
                .map_err(classify_sqlite_error)?;
            Ok(deleted)
        })
    }
}

#[derive(Debug, Clone)]
struct CandidateSessionFile {
    mtime_ms: i64,
    file_name: String,
    path: PathBuf,
}

fn list_candidate_session_files(
    sessions_dir: &Path,
    since_mtime_ms: i64,
) -> Result<Vec<CandidateSessionFile>, DaemonError> {
    let dir_meta = match fs::symlink_metadata(sessions_dir) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(DaemonError::Io(err)),
    };
    if !dir_meta.is_dir() {
        return Ok(Vec::new());
    }

    let entries = match fs::read_dir(sessions_dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(DaemonError::Io(err)),
    };

    let mut candidates = Vec::new();
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if file_name == DREAM_SESSION_FILENAME || !file_name.ends_with(".jsonl") {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let mtime_ms = metadata_mtime_ms(&meta);
        if mtime_ms <= since_mtime_ms {
            continue;
        }
        candidates.push(CandidateSessionFile {
            mtime_ms,
            file_name: file_name.to_owned(),
            path,
        });
    }

    candidates.sort_by(|left, right| {
        right
            .mtime_ms
            .cmp(&left.mtime_ms)
            .then_with(|| left.file_name.cmp(&right.file_name))
    });
    Ok(candidates)
}

fn metadata_mtime_ms(meta: &fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
        .and_then(|dur| i64::try_from(dur.as_millis()).ok())
        .unwrap_or(0)
}

fn has_incremental_transcripts(
    sessions_dir: &Path,
    since_mtime_ms: i64,
) -> Result<bool, DaemonError> {
    let candidates = list_candidate_session_files(sessions_dir, since_mtime_ms)?;
    for candidate in candidates {
        if session_has_user_or_assistant_message(&candidate.path)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn session_has_user_or_assistant_message(path: &Path) -> Result<bool, DaemonError> {
    let file = File::open(path)?;
    let mut reader = BufReader::new(file);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        let read = reader.read_until(b'\n', &mut buf)?;
        if read == 0 {
            break;
        }
        let Ok(obj) = serde_json::from_slice::<Value>(&buf) else {
            continue;
        };
        if let Some((_, role)) = extract_message_entry(&obj)
            && matches!(role, "user" | "assistant")
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Scans `sessions_dir` for non-`dreaming.jsonl` Pi v4 `.jsonl` session files newer than
/// `since_mtime_ms` containing at least one `user` or `assistant` message entry, rendering
/// a bounded excerpt truncated safely at `max_bytes` on a UTF-8 character boundary.
pub fn collect_incremental_transcripts(
    sessions_dir: &Path,
    since_mtime_ms: i64,
    max_bytes: usize,
) -> Result<Option<TranscriptDelta>, DaemonError> {
    let candidates = list_candidate_session_files(sessions_dir, since_mtime_ms)?;
    if candidates.is_empty() {
        return Ok(None);
    }

    let mut max_mtime_ms = since_mtime_ms;
    let mut session_count = 0_usize;
    let mut sections = Vec::new();

    for candidate in candidates {
        let Some(summary) = summarize_session_jsonl(&candidate.path, max_bytes)? else {
            continue;
        };
        session_count += 1;
        max_mtime_ms = max_mtime_ms.max(candidate.mtime_ms);
        sections.push(summary);
    }

    if session_count == 0 {
        return Ok(None);
    }

    let raw_excerpt = sections.join("\n");
    let excerpt = truncate_excerpt_with_notice(&raw_excerpt, max_bytes);

    Ok(Some(TranscriptDelta {
        max_mtime_ms,
        session_count,
        excerpt,
    }))
}

fn truncate_excerpt_with_notice(raw_excerpt: &str, max_bytes: usize) -> String {
    if raw_excerpt.len() <= max_bytes {
        return raw_excerpt.to_owned();
    }
    if max_bytes <= TRUNCATION_NOTICE.len() {
        return truncate_utf8_at_char_boundary(raw_excerpt, max_bytes).to_owned();
    }
    let budget = max_bytes - TRUNCATION_NOTICE.len();
    let prefix = truncate_utf8_at_char_boundary(raw_excerpt, budget);
    format!("{prefix}{TRUNCATION_NOTICE}")
}

fn summarize_session_jsonl(path: &Path, max_bytes: usize) -> Result<Option<String>, DaemonError> {
    let file = File::open(path)?;
    let mut reader = BufReader::new(file);
    let mut buf = Vec::new();

    let mut header_id: Option<String> = None;
    let mut header_cwd: Option<String> = None;
    let mut user_or_assistant_count = 0_usize;
    let mut lines = Vec::new();
    let message_cap = max_bytes.max(1);

    loop {
        buf.clear();
        let read = reader.read_until(b'\n', &mut buf)?;
        if read == 0 {
            break;
        }
        let Ok(obj) = serde_json::from_slice::<Value>(&buf) else {
            continue;
        };

        if obj.get("kind").and_then(Value::as_str) == Some("header") {
            if header_id.is_none() {
                header_id = obj
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
            }
            if header_cwd.is_none() {
                header_cwd = obj
                    .get("cwd")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
            }
            continue;
        }

        let Some((msg, role)) = extract_message_entry(&obj) else {
            continue;
        };

        match role {
            "user" => {
                user_or_assistant_count += 1;
                let text = extract_content_text(msg.get("content"));
                let trimmed = text.trim();
                let snippet = if trimmed.is_empty() {
                    "[non-text user input]"
                } else {
                    truncate_utf8_at_char_boundary(trimmed, message_cap)
                };
                lines.push(format!("- User: {snippet}"));
            }
            "assistant" => {
                user_or_assistant_count += 1;
                let line = format_assistant_line(msg, message_cap);
                lines.push(line);
            }
            "toolResult" => {
                lines.push(format_tool_result_line(
                    msg,
                    MAX_TOOL_RESULT_SUMMARY_BYTES.min(message_cap),
                ));
            }
            _ => {}
        }
    }

    if user_or_assistant_count == 0 {
        return Ok(None);
    }

    let (sidecar_session_id, sidecar_thread) = read_thread_sidecar(path);
    let sidecar_workspace = read_workspace_sidecar(path);
    let session_label = header_id
        .or(sidecar_session_id)
        .or_else(|| path.file_stem().and_then(|s| s.to_str()).map(str::to_owned))
        .unwrap_or_else(|| "session".to_owned());

    let mut meta_parts = Vec::new();
    if let Some(thread) = sidecar_thread {
        meta_parts.push(format!("thread: {thread}"));
    }
    if let Some(ws) = sidecar_workspace {
        meta_parts.push(format!("workspace: {ws}"));
    }
    if let Some(cwd) = header_cwd {
        meta_parts.push(format!("cwd: {cwd}"));
    }

    let mut out = if meta_parts.is_empty() {
        format!("### Session {session_label}\n")
    } else {
        format!("### Session {session_label} ({})\n", meta_parts.join(", "))
    };
    for line in lines {
        out.push_str(&line);
        out.push('\n');
    }
    Ok(Some(out))
}

fn extract_message_entry(obj: &Value) -> Option<(&Value, &str)> {
    let kind_ok = obj
        .get("kind")
        .and_then(Value::as_str)
        .is_none_or(|k| k == "entry");
    if !kind_ok || obj.get("type").and_then(Value::as_str) != Some("message") {
        return None;
    }
    let msg = obj.get("message")?;
    let role = msg.get("role").and_then(Value::as_str)?;
    Some((msg, role))
}

fn format_assistant_line(msg: &Value, message_cap: usize) -> String {
    let text = extract_content_text(msg.get("content"));
    let tool_calls = extract_tool_call_names(msg.get("content"));
    let error_msg = msg
        .get("errorMessage")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let mut parts = Vec::new();
    let trimmed = text.trim();
    if !trimmed.is_empty() {
        parts.push(truncate_utf8_at_char_boundary(trimmed, message_cap).to_owned());
    }
    if !tool_calls.is_empty() {
        parts.push(format!("[tools: {}]", tool_calls.join(", ")));
    }
    if parts.is_empty()
        && let Some(err) = error_msg
    {
        parts.push(format!(
            "[error: {}]",
            truncate_utf8_at_char_boundary(err, MAX_TOOL_RESULT_SUMMARY_BYTES.min(message_cap))
        ));
    }
    if parts.is_empty() {
        "- Assistant: [empty response]".to_owned()
    } else {
        format!("- Assistant: {}", parts.join(" "))
    }
}

fn format_tool_result_line(msg: &Value, cap: usize) -> String {
    let tool_name = msg
        .get("toolName")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("tool");
    let status = if msg.get("isError").and_then(Value::as_bool).unwrap_or(false) {
        "error"
    } else {
        "ok"
    };
    let text = extract_content_text(msg.get("content"));
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        format!("- Tool[{tool_name} {status}]")
    } else {
        let clipped = truncate_utf8_at_char_boundary(&collapsed, cap);
        format!("- Tool[{tool_name} {status}]: {clipped}")
    }
}

fn extract_content_text(content: Option<&Value>) -> String {
    let Some(content) = content else {
        return String::new();
    };
    match content {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => {
            let mut out = String::new();
            for block in blocks {
                if block.get("type").and_then(Value::as_str) == Some("text")
                    && let Some(text) = block.get("text").and_then(Value::as_str)
                {
                    if !out.is_empty() && !text.is_empty() {
                        out.push('\n');
                    }
                    out.push_str(text);
                }
            }
            out
        }
        _ => String::new(),
    }
}

fn extract_tool_call_names(content: Option<&Value>) -> Vec<String> {
    let Some(Value::Array(blocks)) = content else {
        return Vec::new();
    };
    blocks
        .iter()
        .filter(|block| block.get("type").and_then(Value::as_str) == Some("toolCall"))
        .filter_map(|block| block.get("name").and_then(Value::as_str))
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .collect()
}

fn read_thread_sidecar(jsonl_path: &Path) -> (Option<String>, Option<String>) {
    let sidecar_path = jsonl_path.with_extension("thread.json");
    let Ok(raw) = fs::read_to_string(sidecar_path) else {
        return (None, None);
    };
    let Ok(val) = serde_json::from_str::<Value>(&raw) else {
        return (None, None);
    };
    let sid = val
        .get("sessionId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let thread = val
        .get("thread")
        .and_then(|t| serde_json::from_value::<ThreadKey>(t.clone()).ok())
        .map(|t| t.to_string());
    (sid, thread)
}

fn read_workspace_sidecar(jsonl_path: &Path) -> Option<String> {
    let sidecar_path = jsonl_path.with_extension("workspace.json");
    let raw = fs::read_to_string(sidecar_path).ok()?;
    let val = serde_json::from_str::<Value>(&raw).ok()?;
    val.get("workspaceName")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}
