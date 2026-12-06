//! Session JSONL ingestion, live snapshot indexing, startup backfill, and stats.

use std::fs;
use std::io::{BufRead as _, BufReader};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use pi_core::{AbortSignal, ContentBlock, Message};
use pi_plugin::{SessionEntryKind, SessionSnapshot};
use rusqlite::{OptionalExtension, params};
use walkdir::WalkDir;

use super::sqlite::{SqliteEngine, check_cancelled, iso};
use crate::config::{char_len, char_prefix, char_suffix};
use crate::model::StoreError;
use crate::parse_json;

const MAX_MESSAGE_CONTENT_LENGTH: usize = 100 * 1024;
const MAX_TOOL_RESULT_CONTENT_LENGTH: usize = 8 * 1024;
const MAX_TOOL_ARGS_LENGTH: usize = 4 * 1024;
const MAX_TITLE_LENGTH: usize = 120;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct BulkIndexResult {
    pub(crate) sessions_processed: usize,
    pub(crate) sessions_indexed: usize,
    pub(crate) sessions_skipped: usize,
    pub(crate) messages_indexed: usize,
    pub(crate) errors: Vec<String>,
    pub(crate) reached_limit: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProjectSessionStats {
    pub(crate) project: String,
    pub(crate) sessions: usize,
    pub(crate) messages: usize,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct SessionStats {
    pub(crate) total_sessions: usize,
    pub(crate) total_messages: usize,
    pub(crate) projects: Vec<ProjectSessionStats>,
}

#[derive(Debug)]
struct ParsedSession {
    id: String,
    cwd: PathBuf,
    source: String,
    parent_session_id: Option<String>,
    title: Option<String>,
    started_at: String,
    ended_at: Option<String>,
    messages: Vec<IndexedMessage>,
}

struct SessionIndexInput<'a> {
    session_id: &'a str,
    project: &'a str,
    cwd: &'a Path,
    source: &'a str,
    parent_session_id: Option<&'a str>,
    title: Option<&'a str>,
    started_at: &'a str,
    ended_at: Option<&'a str>,
    messages: &'a [IndexedMessage],
}

#[derive(Debug)]
struct IndexedMessage {
    id: String,
    seq: i64,
    role: &'static str,
    content: String,
    timestamp: String,
    tool_calls: Option<Vec<String>>,
    tool_name: Option<String>,
    tool_call_id: Option<String>,
    tool_args: Option<String>,
}

pub(crate) fn index_snapshot_cancellable(
    engine: &SqliteEngine,
    snapshot: &SessionSnapshot,
    cancellation: &[AbortSignal],
) -> Result<usize, StoreError> {
    check_cancelled(cancellation)?;
    let Some(file) = snapshot.file() else {
        return Ok(0);
    };
    if is_ephemeral_hermes_session(file) {
        return Ok(0);
    }
    let header = parse_json::<serde_json::Value>(snapshot.raw_header()).ok();
    let cwd = header
        .as_ref()
        .and_then(|header| header.get("cwd"))
        .and_then(serde_json::Value::as_str)
        .map(PathBuf::from)
        .unwrap_or_default();
    let source = header
        .as_ref()
        .and_then(|header| header.get("source"))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("cli");
    let parent_session_id = header
        .as_ref()
        .and_then(|header| {
            header
                .get("parentSession")
                .or_else(|| header.get("parent_session_id"))
        })
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let explicit_title = header
        .as_ref()
        .and_then(|header| header.get("title"))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let project = project_from_cwd(&cwd);
    let mut rows = snapshot
        .entries()
        .iter()
        .filter(|entry| matches!(entry.kind(), SessionEntryKind::Message))
        .filter_map(|entry| {
            let raw = parse_json::<serde_json::Value>(entry.raw()).ok()?;
            let message = serde_json::from_value::<Message>(raw.get("message")?.clone()).ok()?;
            indexed_message(
                entry.id().to_string(),
                raw.get("timestamp")
                    .and_then(timestamp_value)
                    .unwrap_or_else(|| iso(0)),
                &message,
            )
        })
        .collect::<Vec<_>>();
    assign_sequence_numbers(&mut rows);
    let title = derive_session_title(explicit_title, &rows);
    let started_at = header
        .as_ref()
        .and_then(|header| header.get("timestamp").or_else(|| header.get("createdAt")))
        .and_then(timestamp_value)
        .unwrap_or_else(|| iso(0));
    let result = replace_session(
        engine,
        SessionIndexInput {
            session_id: snapshot.id(),
            project: &project,
            cwd: &cwd,
            source,
            parent_session_id: parent_session_id.as_deref(),
            title: title.as_deref(),
            started_at: &started_at,
            ended_at: None,
            messages: &rows,
        },
        cancellation,
    )?;
    check_cancelled(cancellation)?;
    let metadata = fs::metadata(file)?;
    let modified_ms = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|duration| i64::try_from(duration.as_millis()).ok())
        .unwrap_or(0);
    upsert_session_file(
        engine,
        file,
        snapshot.id(),
        metadata.len(),
        modified_ms,
        cancellation,
    )?;
    Ok(result.0)
}

pub(crate) fn backfill_sessions_cancellable(
    engine: &SqliteEngine,
    max_files_to_index: Option<usize>,
    cancellation: &[AbortSignal],
) -> Result<BulkIndexResult, StoreError> {
    check_cancelled(cancellation)?;
    let mut result = BulkIndexResult::default();
    let connection = engine.open()?;
    let mut changed = Vec::new();
    for root in &engine.session_roots {
        check_cancelled(cancellation)?;
        if !root.exists() {
            continue;
        }
        for entry in WalkDir::new(root)
            .max_depth(2)
            .follow_links(false)
            .into_iter()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_type().is_file())
            .filter(|entry| {
                entry.path().extension().and_then(|value| value.to_str()) == Some("jsonl")
            })
        {
            check_cancelled(cancellation)?;
            let path = entry.path();
            let metadata = match fs::metadata(path) {
                Ok(metadata) => metadata,
                Err(error) => {
                    result.errors.push(format!("{}: {error}", path.display()));
                    continue;
                }
            };
            let modified_ms = metadata
                .modified()
                .ok()
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |duration| duration.as_millis() as i64);
            let existing = connection
                .query_row(
                    "SELECT size,mtime_ms FROM session_files WHERE path=?1",
                    params![path.to_string_lossy()],
                    |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
                )
                .optional()?;
            if existing == Some((metadata.len() as i64, modified_ms)) {
                result.sessions_skipped += 1;
                continue;
            }
            changed.push((path.to_path_buf(), metadata.len(), modified_ms));
        }
    }
    changed.sort_by_key(|item| std::cmp::Reverse(item.2));
    for (path, size, modified_ms) in changed {
        check_cancelled(cancellation)?;
        if max_files_to_index.is_some_and(|limit| result.sessions_processed >= limit) {
            result.reached_limit = true;
            break;
        }
        result.sessions_processed += 1;
        match parse_session_file(&path) {
            Ok(Some(document)) => {
                match index_document(engine, &path, &document, size, modified_ms, cancellation) {
                    Ok((count, skipped)) => {
                        if skipped {
                            result.sessions_skipped += 1;
                        } else {
                            result.sessions_indexed += 1;
                            result.messages_indexed += count;
                        }
                    }
                    Err(error) => result.errors.push(format!("{}: {error}", path.display())),
                }
            }
            Ok(None) => result
                .errors
                .push(format!("Failed to parse: {}", path.display())),
            Err(error) => result.errors.push(format!("{}: {error}", path.display())),
        }
    }
    if !result.reached_limit {
        touch_backfill_timestamp(engine, cancellation)?;
    }
    Ok(result)
}

pub(crate) fn needs_backfill_cancellable(
    engine: &SqliteEngine,
    cancellation: &[AbortSignal],
) -> Result<bool, StoreError> {
    check_cancelled(cancellation)?;
    let connection = engine.open()?;
    let indexed: usize = connection
        .query_row("SELECT COUNT(*) FROM sessions", [], |row| {
            row.get::<_, i64>(0)
        })?
        .try_into()
        .unwrap_or(usize::MAX);
    let mut files = Vec::new();
    for root in &engine.session_roots {
        check_cancelled(cancellation)?;
        if !root.exists() {
            continue;
        }
        for entry in WalkDir::new(root)
            .max_depth(2)
            .follow_links(false)
            .into_iter()
            .filter_map(Result::ok)
        {
            check_cancelled(cancellation)?;
            if entry.file_type().is_file()
                && entry.path().extension().and_then(|value| value.to_str()) == Some("jsonl")
            {
                files.push(entry.into_path());
            }
        }
    }
    if files.len() > indexed {
        return Ok(true);
    }
    for path in files {
        check_cancelled(cancellation)?;
        let metadata = match fs::metadata(&path) {
            Ok(metadata) => metadata,
            Err(_) => return Ok(true),
        };
        let modified_ms = metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .and_then(|duration| i64::try_from(duration.as_millis()).ok())
            .unwrap_or(0);
        let existing = connection
            .query_row(
                "SELECT size,mtime_ms FROM session_files WHERE path=?1",
                params![path.to_string_lossy()],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
            )
            .optional()?;
        if existing
            != Some((
                i64::try_from(metadata.len()).unwrap_or(i64::MAX),
                modified_ms,
            ))
        {
            return Ok(true);
        }
    }
    check_cancelled(cancellation)?;
    let timestamp = connection
        .query_row(
            "SELECT value FROM extension_metadata WHERE key='last_session_backfill'",
            [],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    Ok(timestamp
        .and_then(|timestamp| DateTime::parse_from_rfc3339(&timestamp).ok())
        .is_none_or(|timestamp| {
            Utc::now().signed_duration_since(timestamp.with_timezone(&Utc))
                >= chrono::Duration::days(1)
        }))
}

pub(crate) fn session_file_inventory(engine: &SqliteEngine) -> (usize, usize) {
    let mut files = 0_usize;
    let mut projects = std::collections::HashSet::new();
    for root in &engine.session_roots {
        if !root.exists() {
            continue;
        }
        for entry in WalkDir::new(root)
            .max_depth(2)
            .follow_links(false)
            .into_iter()
            .filter_map(Result::ok)
            .filter(|entry| {
                entry.file_type().is_file()
                    && entry.path().extension().and_then(|value| value.to_str()) == Some("jsonl")
            })
        {
            files = files.saturating_add(1);
            if let Some(parent) = entry.path().parent()
                && parent != root
            {
                projects.insert(parent.to_path_buf());
            }
        }
    }
    (files, projects.len())
}

pub(crate) fn session_stats(engine: &SqliteEngine) -> Result<SessionStats, StoreError> {
    let connection = engine.open()?;
    let total_sessions = connection
        .query_row("SELECT COUNT(*) FROM sessions", [], |row| {
            row.get::<_, i64>(0)
        })?
        .try_into()
        .unwrap_or(usize::MAX);
    let total_messages = connection
        .query_row("SELECT COUNT(*) FROM messages", [], |row| {
            row.get::<_, i64>(0)
        })?
        .try_into()
        .unwrap_or(usize::MAX);
    let projects = {
        let mut statement = connection.prepare(
            "SELECT s.project, COUNT(DISTINCT s.id), COUNT(m.id)
             FROM sessions s LEFT JOIN messages m ON m.session_id=s.id
             GROUP BY s.project ORDER BY s.project",
        )?;
        statement
            .query_map([], |row| {
                Ok(ProjectSessionStats {
                    project: row.get(0)?,
                    sessions: usize::try_from(row.get::<_, i64>(1)?).unwrap_or(usize::MAX),
                    messages: usize::try_from(row.get::<_, i64>(2)?).unwrap_or(usize::MAX),
                })
            })?
            .collect::<Result<Vec<_>, _>>()?
    };
    Ok(SessionStats {
        total_sessions,
        total_messages,
        projects,
    })
}

fn touch_backfill_timestamp(
    engine: &SqliteEngine,
    cancellation: &[AbortSignal],
) -> Result<(), StoreError> {
    check_cancelled(cancellation)?;
    let _write = engine.lock_writes();
    check_cancelled(cancellation)?;
    engine.open_uncoordinated()?.execute(
        "INSERT INTO extension_metadata(key,value) VALUES('last_session_backfill',?1) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        params![Utc::now().to_rfc3339()],
    )?;
    Ok(())
}

fn index_document(
    engine: &SqliteEngine,
    path: &Path,
    document: &ParsedSession,
    size: u64,
    modified_ms: i64,
    cancellation: &[AbortSignal],
) -> Result<(usize, bool), StoreError> {
    check_cancelled(cancellation)?;
    let project = project_from_cwd(&document.cwd);
    let count = replace_session(
        engine,
        SessionIndexInput {
            session_id: &document.id,
            project: &project,
            cwd: &document.cwd,
            source: &document.source,
            parent_session_id: document.parent_session_id.as_deref(),
            title: document.title.as_deref(),
            started_at: &document.started_at,
            ended_at: document.ended_at.as_deref(),
            messages: &document.messages,
        },
        cancellation,
    )?;
    upsert_session_file(engine, path, &document.id, size, modified_ms, cancellation)?;
    Ok(count)
}

fn upsert_session_file(
    engine: &SqliteEngine,
    path: &Path,
    session_id: &str,
    size: u64,
    modified_ms: i64,
    cancellation: &[AbortSignal],
) -> Result<(), StoreError> {
    check_cancelled(cancellation)?;
    let _write = engine.lock_writes();
    check_cancelled(cancellation)?;
    engine.open_uncoordinated()?.execute(
        "INSERT INTO session_files(path,session_id,size,mtime_ms,indexed_at) VALUES(?1,?2,?3,?4,?5) ON CONFLICT(path) DO UPDATE SET session_id=excluded.session_id,size=excluded.size,mtime_ms=excluded.mtime_ms,indexed_at=excluded.indexed_at",
        params![path.to_string_lossy(), session_id, i64::try_from(size).unwrap_or(i64::MAX), modified_ms, Utc::now().to_rfc3339()],
    )?;
    Ok(())
}

fn replace_session(
    engine: &SqliteEngine,
    input: SessionIndexInput<'_>,
    cancellation: &[AbortSignal],
) -> Result<(usize, bool), StoreError> {
    let SessionIndexInput {
        session_id,
        project,
        cwd,
        source,
        parent_session_id,
        title,
        started_at,
        ended_at,
        messages,
    } = input;
    check_cancelled(cancellation)?;
    let _write = engine.lock_writes();
    check_cancelled(cancellation)?;
    let mut connection = engine.open_uncoordinated()?;
    let transaction = connection.transaction()?;
    let existing = transaction
        .query_row(
            "SELECT 1 FROM sessions WHERE id=?1",
            params![session_id],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    let before: i64 = transaction.query_row(
        "SELECT COUNT(*) FROM messages WHERE session_id=?1",
        params![session_id],
        |row| row.get(0),
    )?;
    transaction.execute(
        "INSERT OR IGNORE INTO sessions(id,project,cwd,source,parent_session_id,title,started_at,ended_at,message_count) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",
        params![
            session_id,
            project,
            cwd.to_string_lossy(),
            source,
            parent_session_id,
            title,
            started_at,
            ended_at,
            messages.len() as i64
        ],
    )?;
    {
        let mut insert = transaction.prepare(
            "INSERT INTO messages(id,session_id,seq,role,content,timestamp,tool_calls,tool_name,tool_call_id,tool_args)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)
             ON CONFLICT(id) DO UPDATE SET
               seq=excluded.seq,
               tool_calls=COALESCE(excluded.tool_calls,messages.tool_calls),
               tool_name=COALESCE(excluded.tool_name,messages.tool_name),
               tool_call_id=COALESCE(excluded.tool_call_id,messages.tool_call_id),
               tool_args=COALESCE(excluded.tool_args,messages.tool_args)
             WHERE messages.seq != excluded.seq
                OR (excluded.tool_args IS NOT NULL AND messages.tool_args IS NULL)
                OR (excluded.tool_name IS NOT NULL AND messages.tool_name IS NULL)",
        )?;
        for message in messages {
            check_cancelled(cancellation)?;
            let max_len = if message.role == "tool" {
                MAX_TOOL_RESULT_CONTENT_LENGTH
            } else {
                MAX_MESSAGE_CONTENT_LENGTH
            };
            insert.execute(params![
                message.id,
                session_id,
                message.seq,
                message.role,
                truncate_to_limit(&message.content, max_len),
                message.timestamp,
                message
                    .tool_calls
                    .as_ref()
                    .map(|tools| serde_json::to_string(tools).unwrap_or_default()),
                message.tool_name,
                message.tool_call_id,
                message.tool_args,
            ])?;
        }
    }
    transaction.execute(
        "UPDATE sessions SET
           project=?1,
           cwd=?2,
           source=COALESCE(?3,source),
           parent_session_id=COALESCE(?4,parent_session_id),
           title=COALESCE(?5,title),
           ended_at=COALESCE(?6,ended_at),
           message_count=(SELECT COUNT(*) FROM messages WHERE session_id=?7)
         WHERE id=?7",
        params![
            project,
            cwd.to_string_lossy(),
            source,
            parent_session_id,
            title,
            ended_at,
            session_id
        ],
    )?;
    let after: i64 = transaction.query_row(
        "SELECT COUNT(*) FROM messages WHERE session_id=?1",
        params![session_id],
        |row| row.get(0),
    )?;
    check_cancelled(cancellation)?;
    transaction.commit()?;
    let indexed = usize::try_from(after.saturating_sub(before)).unwrap_or_default();
    Ok((indexed, existing && indexed == 0))
}

fn parse_session_file(path: &Path) -> Result<Option<ParsedSession>, std::io::Error> {
    let file = fs::File::open(path)?;
    let mut session_id = None;
    let mut cwd = None;
    let mut source = "cli".to_string();
    let mut parent_session_id = None;
    let mut explicit_title = None;
    let mut started_at = None;
    let mut messages = Vec::new();

    for line in BufReader::new(file).lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let Ok(entry) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue;
        };
        let is_header = entry.get("type").and_then(serde_json::Value::as_str) == Some("session")
            || entry.get("kind").and_then(serde_json::Value::as_str) == Some("header");
        if is_header {
            session_id = entry
                .get("id")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string);
            cwd = entry
                .get("cwd")
                .and_then(serde_json::Value::as_str)
                .map(PathBuf::from);
            if let Some(value) = entry
                .get("source")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                source = value.to_string();
            }
            parent_session_id = entry
                .get("parentSession")
                .or_else(|| entry.get("parent_session_id"))
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string);
            explicit_title = entry
                .get("title")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string);
            started_at = entry
                .get("timestamp")
                .or_else(|| entry.get("createdAt"))
                .and_then(timestamp_value);
            continue;
        }
        if entry.get("type").and_then(serde_json::Value::as_str) != Some("message") {
            continue;
        }
        let Some(id) = entry
            .get("id")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
        else {
            continue;
        };
        let Some(timestamp) = entry.get("timestamp").and_then(timestamp_value) else {
            continue;
        };
        let Some(message) = entry.get("message").and_then(serde_json::Value::as_object) else {
            continue;
        };
        let role = match message.get("role").and_then(serde_json::Value::as_str) {
            Some("user") => "user",
            Some("assistant") => "assistant",
            Some("system") => "system",
            Some("tool" | "toolResult") => "tool",
            _ => continue,
        };
        let content_value = message.get("content");
        let content = extract_text_content(content_value);
        let (tool_calls, tool_args) = if role == "assistant" {
            extract_tool_calls_and_args(content_value)
        } else {
            (None, None)
        };
        let (tool_name, tool_call_id) = if role == "tool" {
            let name = message
                .get("toolName")
                .or_else(|| message.get("tool_name"))
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string);
            let call_id = message
                .get("toolCallId")
                .or_else(|| message.get("tool_call_id"))
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string);
            (name, call_id)
        } else {
            (None, None)
        };
        if content.is_empty() && tool_calls.is_none() {
            continue;
        }
        messages.push(IndexedMessage {
            id,
            seq: 0,
            role,
            content,
            timestamp,
            tool_calls,
            tool_name,
            tool_call_id,
            tool_args,
        });
    }

    assign_sequence_numbers(&mut messages);
    let title = derive_session_title(explicit_title, &messages);

    Ok(match (session_id, cwd, started_at) {
        (Some(id), Some(cwd), Some(started_at)) => Some(ParsedSession {
            id,
            cwd,
            source,
            parent_session_id,
            title,
            started_at,
            ended_at: None,
            messages,
        }),
        _ => None,
    })
}

fn extract_text_content(content: Option<&serde_json::Value>) -> String {
    if let Some(content) = content.and_then(serde_json::Value::as_str) {
        return content.to_string();
    }
    content
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|block| {
            let block = block.as_object()?;
            (block.get("type").and_then(serde_json::Value::as_str) == Some("text"))
                .then(|| block.get("text").and_then(serde_json::Value::as_str))
                .flatten()
        })
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string()
}

fn extract_tool_calls_and_args(
    content: Option<&serde_json::Value>,
) -> (Option<Vec<String>>, Option<String>) {
    let mut names = Vec::new();
    let mut args = Vec::new();
    for block in content
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
    {
        let Some(block) = block.as_object() else {
            continue;
        };
        if !matches!(
            block.get("type").and_then(serde_json::Value::as_str),
            Some("toolCall" | "tool_use")
        ) {
            continue;
        }
        let Some(name) = block.get("name").and_then(serde_json::Value::as_str) else {
            continue;
        };
        names.push(name.to_string());
        if let Some(arg_val) = block.get("arguments").or_else(|| block.get("input"))
            && let Ok(serialized) = serde_json::to_string(arg_val)
            && !serialized.is_empty()
            && serialized != "{}"
            && serialized != "null"
        {
            args.push(format!("{name}({serialized})"));
        }
    }
    let tool_calls = (!names.is_empty()).then_some(names);
    let tool_args = if args.is_empty() {
        None
    } else {
        Some(truncate_to_limit(&args.join("; "), MAX_TOOL_ARGS_LENGTH))
    };
    (tool_calls, tool_args)
}

fn assign_sequence_numbers(messages: &mut [IndexedMessage]) {
    for (index, message) in messages.iter_mut().enumerate() {
        message.seq = i64::try_from(index).unwrap_or(i64::MAX);
    }
}

fn derive_session_title(explicit: Option<String>, messages: &[IndexedMessage]) -> Option<String> {
    if let Some(title) = explicit.filter(|title| !title.trim().is_empty()) {
        return Some(clip_single_line(&title, MAX_TITLE_LENGTH));
    }
    messages
        .iter()
        .find(|message| message.role == "user" && !message.content.trim().is_empty())
        .map(|message| clip_single_line(&message.content, MAX_TITLE_LENGTH))
}

fn clip_single_line(text: &str, max_chars: usize) -> String {
    let first_line = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if char_len(&first_line) <= max_chars {
        first_line
    } else {
        format!("{}…", char_prefix(&first_line, max_chars.saturating_sub(1)))
    }
}

fn timestamp_value(value: &serde_json::Value) -> Option<String> {
    value
        .as_str()
        .map(str::to_string)
        .or_else(|| value.as_i64().map(iso))
        .or_else(|| {
            value
                .as_u64()
                .and_then(|value| i64::try_from(value).ok())
                .map(iso)
        })
}

fn project_from_cwd(cwd: &Path) -> String {
    cwd.file_name()
        .and_then(|value| value.to_str())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| cwd.to_str().unwrap_or("unknown"))
        .to_string()
}

fn is_ephemeral_hermes_session(path: &Path) -> bool {
    path.components().any(|component| {
        component
            .as_os_str()
            .to_str()
            .is_some_and(|part| part.starts_with("pi-hermes-prompt-"))
    })
}

fn indexed_message(id: String, timestamp: String, message: &Message) -> Option<IndexedMessage> {
    match message {
        Message::User(user) => {
            let content = join_text_blocks(&user.content);
            if content.is_empty() {
                return None;
            }
            Some(IndexedMessage {
                id,
                seq: 0,
                role: "user",
                content,
                timestamp,
                tool_calls: None,
                tool_name: None,
                tool_call_id: None,
                tool_args: None,
            })
        }
        Message::Assistant(assistant) => {
            let content = join_text_blocks(&assistant.content);
            let mut names = Vec::new();
            let mut args = Vec::new();
            for block in &assistant.content {
                if let ContentBlock::ToolCall(call) = block {
                    names.push(call.name.clone());
                    let raw = call.arguments.get().trim();
                    if !raw.is_empty() && raw != "{}" && raw != "null" {
                        args.push(format!("{}({raw})", call.name));
                    }
                }
            }
            let tool_calls = (!names.is_empty()).then_some(names);
            let tool_args = if args.is_empty() {
                None
            } else {
                Some(truncate_to_limit(&args.join("; "), MAX_TOOL_ARGS_LENGTH))
            };
            if content.is_empty() && tool_calls.is_none() {
                return None;
            }
            Some(IndexedMessage {
                id,
                seq: 0,
                role: "assistant",
                content,
                timestamp,
                tool_calls,
                tool_name: None,
                tool_call_id: None,
                tool_args,
            })
        }
        Message::ToolResult(result) => {
            let content = join_text_blocks(&result.content);
            if content.is_empty() {
                return None;
            }
            Some(IndexedMessage {
                id,
                seq: 0,
                role: "tool",
                content,
                timestamp,
                tool_calls: None,
                tool_name: (!result.tool_name.trim().is_empty()).then(|| result.tool_name.clone()),
                tool_call_id: (!result.tool_call_id.as_str().trim().is_empty())
                    .then(|| result.tool_call_id.as_str().to_string()),
                tool_args: None,
            })
        }
        Message::System(_) | Message::Custom(_) => None,
    }
}

fn join_text_blocks(blocks: &[ContentBlock]) -> String {
    blocks
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string()
}

fn truncate_to_limit(content: &str, max_length: usize) -> String {
    let count = char_len(content);
    if count <= max_length {
        return content.to_string();
    }
    let notice = format!("\n... (truncated, {count} chars total)\n");
    let retained = max_length.saturating_sub(char_len(&notice));
    let prefix = retained.div_ceil(2);
    let suffix = retained / 2;
    format!(
        "{}{}{}",
        char_prefix(content, prefix),
        notice,
        char_suffix(content, suffix)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancelled_session_index_stops_before_opening_a_transaction() {
        let directory = tempfile::tempdir().expect("temp directory");
        let engine =
            SqliteEngine::new(directory.path().join("sessions.db"), Vec::new()).expect("database");
        let (abort, signal) = pi_core::AbortHandle::new();
        abort.abort();

        let error = replace_session(
            &engine,
            SessionIndexInput {
                session_id: "cancelled",
                project: "project",
                cwd: Path::new("/project"),
                source: "cli",
                parent_session_id: None,
                title: None,
                started_at: "2026-09-10T00:00:00Z",
                ended_at: None,
                messages: &[],
            },
            &[signal],
        )
        .expect_err("cancelled write must not commit");

        assert!(matches!(error, StoreError::Aborted));
        assert_eq!(session_stats(&engine).expect("stats").total_sessions, 0);
    }

    #[test]
    fn large_messages_keep_both_ends() {
        let value = format!("start{}end", "x".repeat(MAX_MESSAGE_CONTENT_LENGTH));
        let truncated = truncate_to_limit(&value, MAX_MESSAGE_CONTENT_LENGTH);
        assert!(truncated.starts_with("start"));
        assert!(truncated.ends_with("end"));
        assert!(truncated.contains("truncated"));
    }

    #[test]
    fn parser_matches_pi_jsonl_and_ignores_ephemeral_blocks() {
        let directory = tempfile::tempdir().expect("temp directory");
        let path = directory.path().join("session.jsonl");
        fs::write(
            &path,
            [
                serde_json::json!({"type":"session","id":"s1","timestamp":"2026-05-03T00:00:00Z","cwd":"/work/demo"}).to_string(),
                "not valid json".to_string(),
                serde_json::json!({"type":"thinking_level_change","id":"ignored","timestamp":"2026-05-03T00:00:01Z"}).to_string(),
                serde_json::json!({
                    "type":"message",
                    "id":"m1",
                    "timestamp":"2026-05-03T00:01:00Z",
                    "message":{
                        "role":"assistant",
                        "content":[
                            {"type":"thinking","thinking":"private"},
                            {"type":"text","text":"I inspected the file."},
                            {"type":"tool_use","name":"read","input":{"path":"Cargo.toml"}},
                            {"type":"toolCall","name":"bash","arguments":{"command":"cargo test"}},
                            {"type":"tool_result","content":[{"type":"text","text":"large output"}]}
                        ]
                    }
                }).to_string(),
                serde_json::json!({
                    "type":"message",
                    "id":"m2",
                    "timestamp":"2026-05-03T00:02:00Z",
                    "message":{"role":"toolResult","toolName":"bash","toolCallId":"call-1","content":[{"type":"text","text":"test result: ok."}]}
                }).to_string(),
            ]
            .join("\n"),
        )
        .expect("write session fixture");

        let parsed = parse_session_file(&path)
            .expect("parse session")
            .expect("valid session");
        assert_eq!(parsed.id, "s1");
        assert_eq!(parsed.cwd, Path::new("/work/demo"));
        assert_eq!(parsed.source, "cli");
        assert_eq!(parsed.messages.len(), 2);
        assert_eq!(parsed.messages[0].seq, 0);
        assert_eq!(parsed.messages[0].content, "I inspected the file.");
        assert_eq!(
            parsed.messages[0].tool_calls.as_deref(),
            Some(["read".to_string(), "bash".to_string()].as_slice())
        );
        assert!(
            parsed.messages[0]
                .tool_args
                .as_deref()
                .is_some_and(|args| args.contains("Cargo.toml") && args.contains("cargo test"))
        );
        assert_eq!(parsed.messages[1].seq, 1);
        assert_eq!(parsed.messages[1].role, "tool");
        assert_eq!(parsed.messages[1].tool_name.as_deref(), Some("bash"));
        assert_eq!(parsed.messages[1].tool_call_id.as_deref(), Some("call-1"));
        assert_eq!(parsed.messages[1].content, "test result: ok.");
    }
}
