//! Hermes 4-shape session search query engine:
//! - Browse: list recent sessions with project/source filters and pagination
//! - Discovery: full-text FTS5 (content + tool_calls + tool_args) with lineage deduplication
//! - Read: paginated chronological transcript of a specific session
//! - Scroll: contextual message window around an anchor message ID or sequence number

use std::collections::{HashMap, HashSet};

use rusqlite::{Connection, OptionalExtension, params};

use super::sqlite::{
    SqliteEngine, collect_terms, escape_like, has_explicit_operator, is_fts_error,
    is_short_cjk_literal, normalize_fts_query, quote_terms,
};
use crate::config::{char_len, char_prefix};
use crate::model::StoreError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SessionQuery {
    pub(crate) query: Option<String>,
    pub(crate) session_id: Option<String>,
    pub(crate) around_message_id: Option<String>,
    pub(crate) window: usize,
    pub(crate) role_filter: Vec<String>,
    pub(crate) project: Option<String>,
    pub(crate) source: Option<String>,
    pub(crate) since: Option<String>,
    pub(crate) offset: usize,
    pub(crate) limit: usize,
    pub(crate) snippet_chars: usize,
}

impl Default for SessionQuery {
    fn default() -> Self {
        Self {
            query: None,
            session_id: None,
            around_message_id: None,
            window: 5,
            role_filter: Vec::new(),
            project: None,
            source: None,
            since: None,
            offset: 0,
            limit: 10,
            snippet_chars: 1_200,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SessionSummary {
    pub(crate) session_id: String,
    pub(crate) project: String,
    pub(crate) cwd: String,
    pub(crate) source: String,
    pub(crate) parent_session_id: Option<String>,
    pub(crate) title: Option<String>,
    pub(crate) started_at: String,
    pub(crate) ended_at: Option<String>,
    pub(crate) message_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SessionMessageView {
    pub(crate) id: String,
    pub(crate) seq: i64,
    pub(crate) role: String,
    pub(crate) content: String,
    pub(crate) snippet: String,
    pub(crate) timestamp: String,
    pub(crate) tool_calls: Vec<String>,
    pub(crate) tool_name: Option<String>,
    pub(crate) tool_call_id: Option<String>,
    pub(crate) tool_args: Option<String>,
    pub(crate) is_anchor: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SessionSearchHit {
    pub(crate) session_id: String,
    pub(crate) message_id: String,
    pub(crate) seq: i64,
    pub(crate) project: String,
    pub(crate) source: String,
    pub(crate) parent_session_id: Option<String>,
    pub(crate) title: Option<String>,
    pub(crate) role: String,
    pub(crate) content: String,
    pub(crate) timestamp: String,
    pub(crate) snippet: String,
    pub(crate) tool_calls: Vec<String>,
    pub(crate) tool_name: Option<String>,
    pub(crate) tool_args: Option<String>,
    pub(crate) match_count_in_lineage: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SessionQueryResult {
    Browse {
        total_sessions: usize,
        offset: usize,
        limit: usize,
        sessions: Vec<SessionSummary>,
    },
    Discovery {
        query: String,
        hits: Vec<SessionSearchHit>,
        deduplicated_sessions: usize,
    },
    Read {
        session: SessionSummary,
        total_messages: usize,
        offset: usize,
        limit: usize,
        messages: Vec<SessionMessageView>,
    },
    Scroll {
        session: SessionSummary,
        anchor_message_id: String,
        anchor_seq: i64,
        window: usize,
        messages: Vec<SessionMessageView>,
        prev_anchor: Option<String>,
        next_anchor: Option<String>,
        has_before: bool,
        has_after: bool,
    },
    NotFound {
        message: String,
    },
}

pub(crate) fn parse_role_filter(raw: &str) -> Result<Vec<String>, String> {
    let mut roles = Vec::new();
    for part in raw.split(',') {
        let normalized = match part.trim().to_ascii_lowercase().as_str() {
            "" => continue,
            "user" => "user",
            "assistant" => "assistant",
            "system" => "system",
            "tool" | "toolresult" | "tool_result" => "tool",
            invalid => {
                return Err(format!(
                    "Unsupported role_filter value '{invalid}'. Expected comma-separated values from: user, assistant, tool, system."
                ));
            }
        };
        if !roles.iter().any(|existing| existing == normalized) {
            roles.push(normalized.to_string());
        }
    }
    Ok(roles)
}

pub(crate) fn query_sessions(
    engine: &SqliteEngine,
    request: &SessionQuery,
) -> Result<SessionQueryResult, StoreError> {
    let connection = engine.open()?;
    let session_id = request
        .session_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let around_message_id = request
        .around_message_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let query = request
        .query
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());

    match (session_id, around_message_id, query) {
        (None, Some(_), _) => Ok(SessionQueryResult::NotFound {
            message: "session_id is required when around_message_id is specified.".to_string(),
        }),
        (Some(session_ref), Some(anchor_ref), _) => {
            scroll_session(&connection, session_ref, anchor_ref, request).map_err(Into::into)
        }
        (Some(session_ref), None, _) => {
            read_session(&connection, session_ref, request).map_err(Into::into)
        }
        (None, None, Some(search_text)) => {
            discover_sessions(&connection, search_text, request).map_err(Into::into)
        }
        (None, None, None) => browse_sessions(&connection, request).map_err(Into::into),
    }
}

fn browse_sessions(
    connection: &Connection,
    request: &SessionQuery,
) -> Result<SessionQueryResult, rusqlite::Error> {
    let limit = request.limit.clamp(1, 50);
    let offset = request.offset;
    let mut clauses = Vec::new();
    let mut values: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
    if let Some(project) = request
        .project
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        clauses.push("project=?".to_string());
        values.push(Box::new(project.to_string()));
    }
    if let Some(source) = request
        .source
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        clauses.push("source=?".to_string());
        values.push(Box::new(source.to_string()));
    }
    if let Some(since) = request
        .since
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        clauses.push("started_at>=?".to_string());
        values.push(Box::new(since.to_string()));
    }
    let where_clause = if clauses.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", clauses.join(" AND "))
    };

    let count_refs = as_sql_refs(&values);
    let total_sessions: usize = connection
        .query_row(
            &format!("SELECT COUNT(*) FROM sessions{where_clause}"),
            count_refs.as_slice(),
            |row| row.get::<_, i64>(0),
        )?
        .try_into()
        .unwrap_or(usize::MAX);

    values.push(Box::new(limit as i64));
    values.push(Box::new(offset as i64));
    let query_refs = as_sql_refs(&values);
    let mut statement = connection.prepare(&format!(
        "SELECT id,project,cwd,source,parent_session_id,title,started_at,ended_at,message_count
         FROM sessions{where_clause}
         ORDER BY started_at DESC, id DESC
         LIMIT ? OFFSET ?"
    ))?;
    let sessions = statement
        .query_map(query_refs.as_slice(), map_session_summary)?
        .collect::<Result<Vec<_>, _>>()?;

    Ok(SessionQueryResult::Browse {
        total_sessions,
        offset,
        limit,
        sessions,
    })
}

fn read_session(
    connection: &Connection,
    session_ref: &str,
    request: &SessionQuery,
) -> Result<SessionQueryResult, rusqlite::Error> {
    let session = match resolve_session(connection, session_ref)? {
        SessionLookup::Found(session) => session,
        SessionLookup::Missing(message) => return Ok(SessionQueryResult::NotFound { message }),
    };

    let limit = request.limit.clamp(1, 50);
    let offset = request.offset;
    let snippet_chars = request.snippet_chars.clamp(100, 10_000);

    let mut clauses = vec!["session_id=?".to_string()];
    let mut values: Vec<Box<dyn rusqlite::ToSql>> = vec![Box::new(session.session_id.clone())];
    append_role_filter(&mut clauses, &mut values, &request.role_filter, "role");
    let where_clause = clauses.join(" AND ");

    let count_refs = as_sql_refs(&values);
    let total_messages: usize = connection
        .query_row(
            &format!("SELECT COUNT(*) FROM messages WHERE {where_clause}"),
            count_refs.as_slice(),
            |row| row.get::<_, i64>(0),
        )?
        .try_into()
        .unwrap_or(usize::MAX);

    values.push(Box::new(limit as i64));
    values.push(Box::new(offset as i64));
    let query_refs = as_sql_refs(&values);
    let mut statement = connection.prepare(&format!(
        "SELECT id,seq,role,content,timestamp,tool_calls,tool_name,tool_call_id,tool_args
         FROM messages
         WHERE {where_clause}
         ORDER BY seq ASC, rowid ASC
         LIMIT ? OFFSET ?"
    ))?;
    let messages = statement
        .query_map(query_refs.as_slice(), |row| {
            map_message_view(row, snippet_chars, false)
        })?
        .collect::<Result<Vec<_>, _>>()?;

    Ok(SessionQueryResult::Read {
        session,
        total_messages,
        offset,
        limit,
        messages,
    })
}

fn scroll_session(
    connection: &Connection,
    session_ref: &str,
    anchor_ref: &str,
    request: &SessionQuery,
) -> Result<SessionQueryResult, rusqlite::Error> {
    let session = match resolve_session(connection, session_ref)? {
        SessionLookup::Found(session) => session,
        SessionLookup::Missing(message) => return Ok(SessionQueryResult::NotFound { message }),
    };
    let snippet_chars = request.snippet_chars.clamp(100, 10_000);
    let window = request.window.clamp(1, 20);

    let Some(anchor) =
        resolve_anchor_message(connection, &session.session_id, anchor_ref, snippet_chars)?
    else {
        return Ok(SessionQueryResult::NotFound {
            message: format!(
                "Message '{anchor_ref}' was not found in session '{}'.",
                session.session_id
            ),
        });
    };

    let mut before_clauses = vec!["session_id=?".to_string(), "seq<?".to_string()];
    let mut before_values: Vec<Box<dyn rusqlite::ToSql>> =
        vec![Box::new(session.session_id.clone()), Box::new(anchor.seq)];
    append_role_filter(
        &mut before_clauses,
        &mut before_values,
        &request.role_filter,
        "role",
    );
    before_values.push(Box::new((window + 1) as i64));
    let before_refs = as_sql_refs(&before_values);
    let mut before_stmt = connection.prepare(&format!(
        "SELECT id,seq,role,content,timestamp,tool_calls,tool_name,tool_call_id,tool_args
         FROM messages
         WHERE {}
         ORDER BY seq DESC, rowid DESC
         LIMIT ?",
        before_clauses.join(" AND ")
    ))?;
    let mut before = before_stmt
        .query_map(before_refs.as_slice(), |row| {
            map_message_view(row, snippet_chars, false)
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let has_before = before.len() > window;
    let prev_anchor = if has_before {
        before.pop().map(|message| message.id)
    } else {
        None
    };
    before.reverse();

    let mut after_clauses = vec!["session_id=?".to_string(), "seq>?".to_string()];
    let mut after_values: Vec<Box<dyn rusqlite::ToSql>> =
        vec![Box::new(session.session_id.clone()), Box::new(anchor.seq)];
    append_role_filter(
        &mut after_clauses,
        &mut after_values,
        &request.role_filter,
        "role",
    );
    after_values.push(Box::new((window + 1) as i64));
    let after_refs = as_sql_refs(&after_values);
    let mut after_stmt = connection.prepare(&format!(
        "SELECT id,seq,role,content,timestamp,tool_calls,tool_name,tool_call_id,tool_args
         FROM messages
         WHERE {}
         ORDER BY seq ASC, rowid ASC
         LIMIT ?",
        after_clauses.join(" AND ")
    ))?;
    let mut after = after_stmt
        .query_map(after_refs.as_slice(), |row| {
            map_message_view(row, snippet_chars, false)
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let has_after = after.len() > window;
    let next_anchor = if has_after {
        after.pop().map(|message| message.id)
    } else {
        None
    };

    let anchor_message_id = anchor.id.clone();
    let anchor_seq = anchor.seq;
    let mut messages = Vec::with_capacity(before.len() + 1 + after.len());
    messages.extend(before);
    messages.push(anchor);
    messages.extend(after);

    Ok(SessionQueryResult::Scroll {
        session,
        anchor_message_id,
        anchor_seq,
        window,
        messages,
        prev_anchor,
        next_anchor,
        has_before,
        has_after,
    })
}

fn discover_sessions(
    connection: &Connection,
    query: &str,
    request: &SessionQuery,
) -> Result<SessionQueryResult, rusqlite::Error> {
    let limit = request.limit.clamp(1, 20);
    let fetch_limit = (limit.saturating_mul(6)).clamp(limit, 200);
    let raw_hits = run_discovery_candidates(connection, query, request, fetch_limit)?;
    let (hits, deduplicated_sessions) = deduplicate_by_lineage(connection, raw_hits, limit)?;
    Ok(SessionQueryResult::Discovery {
        query: query.to_string(),
        hits,
        deduplicated_sessions,
    })
}

fn run_discovery_candidates(
    connection: &Connection,
    query: &str,
    request: &SessionQuery,
    fetch_limit: usize,
) -> Result<Vec<SessionSearchHit>, rusqlite::Error> {
    let normalized = normalize_fts_query(query, false);
    let mut parse_failed = false;
    let exact = match session_search_query(connection, Some(&normalized), &[], request, fetch_limit)
    {
        Ok(rows) => rows,
        Err(error) if is_fts_error(&error) => {
            parse_failed = true;
            Vec::new()
        }
        Err(error) => return Err(error),
    };
    if !exact.is_empty() {
        return Ok(exact);
    }
    if is_short_cjk_literal(query) {
        return session_search_query(
            connection,
            None,
            &[query.trim().to_string()],
            request,
            fetch_limit,
        );
    }
    if has_explicit_operator(query) {
        if !parse_failed {
            return Ok(exact);
        }
        let natural = normalize_fts_query(query, true);
        if !natural.is_empty() && natural != normalized {
            if let Ok(rows) =
                session_search_query(connection, Some(&natural), &[], request, fetch_limit)
                && !rows.is_empty()
            {
                return Ok(rows);
            }
            let terms = collect_terms(query);
            if terms.len() > 1 {
                let fallback = quote_terms(&terms, " OR ");
                if fallback != natural
                    && let Ok(rows) =
                        session_search_query(connection, Some(&fallback), &[], request, fetch_limit)
                    && !rows.is_empty()
                {
                    return Ok(rows);
                }
            }
        }
        return session_search_query(
            connection,
            None,
            &collect_terms(query),
            request,
            fetch_limit,
        );
    }
    let terms = collect_terms(query);
    if terms.len() > 1 {
        let fallback = quote_terms(&terms, " OR ");
        if let Ok(rows) =
            session_search_query(connection, Some(&fallback), &[], request, fetch_limit)
            && !rows.is_empty()
        {
            return Ok(rows);
        }
    }
    session_search_query(connection, None, &terms, request, fetch_limit)
}

fn session_search_query(
    connection: &Connection,
    fts: Option<&str>,
    terms: &[String],
    request: &SessionQuery,
    fetch_limit: usize,
) -> Result<Vec<SessionSearchHit>, rusqlite::Error> {
    if fts.is_none() && terms.is_empty() {
        return Ok(Vec::new());
    }
    let snippet_chars = request.snippet_chars.clamp(100, 10_000);
    let mut clauses = Vec::new();
    let mut values: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
    if let Some(query) = fts {
        clauses.push(
            "m.rowid IN (SELECT rowid FROM message_fts WHERE message_fts MATCH ?)".to_string(),
        );
        values.push(Box::new(query.to_string()));
    } else {
        let conditions = (0..terms.len())
            .map(|_| {
                "(m.content LIKE ? ESCAPE '\\' OR COALESCE(m.tool_calls,'') LIKE ? ESCAPE '\\' OR COALESCE(m.tool_args,'') LIKE ? ESCAPE '\\')"
            })
            .collect::<Vec<_>>()
            .join(" OR ");
        clauses.push(format!("({conditions})"));
        for term in terms {
            let pattern = format!("%{}%", escape_like(term));
            values.push(Box::new(pattern.clone()));
            values.push(Box::new(pattern.clone()));
            values.push(Box::new(pattern));
        }
    }
    if let Some(project) = request
        .project
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        clauses.push("s.project=?".to_string());
        values.push(Box::new(project.to_string()));
    }
    if let Some(source) = request
        .source
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        clauses.push("s.source=?".to_string());
        values.push(Box::new(source.to_string()));
    }
    append_role_filter(&mut clauses, &mut values, &request.role_filter, "m.role");
    if let Some(since) = request
        .since
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        clauses.push("m.timestamp>=?".to_string());
        values.push(Box::new(since.to_string()));
    }
    values.push(Box::new(fetch_limit as i64));
    let sql = format!(
        "SELECT m.session_id,m.id,m.seq,s.project,s.source,s.parent_session_id,s.title,m.role,m.content,m.timestamp,m.tool_calls,m.tool_name,m.tool_args
         FROM messages m
         JOIN sessions s ON s.id=m.session_id
         WHERE {}
         ORDER BY m.timestamp DESC, m.seq DESC
         LIMIT ?",
        clauses.join(" AND ")
    );
    let references = as_sql_refs(&values);
    let mut statement = connection.prepare(&sql)?;
    statement
        .query_map(references.as_slice(), |row| {
            let content: String = row.get(8)?;
            let tool_calls = parse_tool_calls_json(row.get::<_, Option<String>>(10)?);
            let tool_args: Option<String> = row.get(12)?;
            let preview_source = if content.trim().is_empty() {
                tool_args.as_deref().unwrap_or_default()
            } else {
                content.as_str()
            };
            Ok(SessionSearchHit {
                session_id: row.get(0)?,
                message_id: row.get(1)?,
                seq: row.get(2)?,
                project: row.get(3)?,
                source: row.get(4)?,
                parent_session_id: row.get(5)?,
                title: row.get(6)?,
                role: row.get(7)?,
                snippet: clip(preview_source, snippet_chars),
                content,
                timestamp: row.get(9)?,
                tool_calls,
                tool_name: row.get(11)?,
                tool_args,
                match_count_in_lineage: 1,
            })
        })?
        .collect()
}

fn deduplicate_by_lineage(
    connection: &Connection,
    candidates: Vec<SessionSearchHit>,
    limit: usize,
) -> Result<(Vec<SessionSearchHit>, usize), rusqlite::Error> {
    let mut parent_cache: HashMap<String, Option<String>> = HashMap::new();
    let mut root_to_index: HashMap<String, usize> = HashMap::new();
    let mut results: Vec<SessionSearchHit> = Vec::new();
    let mut deduplicated = 0_usize;

    for hit in candidates {
        parent_cache
            .entry(hit.session_id.clone())
            .or_insert_with(|| hit.parent_session_id.clone());
        let root = resolve_lineage_root(connection, &hit.session_id, &mut parent_cache)?;
        if let Some(&index) = root_to_index.get(&root) {
            results[index].match_count_in_lineage =
                results[index].match_count_in_lineage.saturating_add(1);
            deduplicated = deduplicated.saturating_add(1);
        } else if results.len() < limit {
            root_to_index.insert(root, results.len());
            results.push(hit);
        }
    }
    Ok((results, deduplicated))
}

fn resolve_lineage_root(
    connection: &Connection,
    session_id: &str,
    parent_cache: &mut HashMap<String, Option<String>>,
) -> Result<String, rusqlite::Error> {
    let mut current = session_id.to_string();
    let mut visited = HashSet::new();
    visited.insert(current.clone());
    for _ in 0..64 {
        let parent = if let Some(cached) = parent_cache.get(&current) {
            cached.clone()
        } else {
            let fetched = connection
                .query_row(
                    "SELECT parent_session_id FROM sessions WHERE id=?1",
                    params![current],
                    |row| row.get::<_, Option<String>>(0),
                )
                .optional()?
                .flatten();
            parent_cache.insert(current.clone(), fetched.clone());
            fetched
        };
        let Some(next) = parent.filter(|value| !value.trim().is_empty()) else {
            break;
        };
        if !visited.insert(next.clone()) {
            break;
        }
        current = next;
    }
    Ok(current)
}

enum SessionLookup {
    Found(SessionSummary),
    Missing(String),
}

fn resolve_session(
    connection: &Connection,
    session_ref: &str,
) -> Result<SessionLookup, rusqlite::Error> {
    let normalized = session_ref
        .trim()
        .strip_prefix("@session:")
        .unwrap_or(session_ref.trim());
    if let Some(exact) = connection
        .query_row(
            "SELECT id,project,cwd,source,parent_session_id,title,started_at,ended_at,message_count
             FROM sessions WHERE id=?1",
            params![normalized],
            map_session_summary,
        )
        .optional()?
    {
        return Ok(SessionLookup::Found(exact));
    }

    let prefix_pattern = format!("{}%", escape_like(normalized));
    let mut statement = connection.prepare(
        "SELECT id,project,cwd,source,parent_session_id,title,started_at,ended_at,message_count
         FROM sessions
         WHERE id LIKE ?1 ESCAPE '\\'
         ORDER BY started_at DESC
         LIMIT 5",
    )?;
    let matches = statement
        .query_map(params![prefix_pattern], map_session_summary)?
        .collect::<Result<Vec<_>, _>>()?;
    match matches.len() {
        0 => Ok(SessionLookup::Missing(format!(
            "No indexed session matched '{session_ref}'. Call session_search with no arguments to browse recent sessions."
        ))),
        1 => Ok(SessionLookup::Found(
            matches.into_iter().next().expect("single match"),
        )),
        _ => {
            let candidates = matches
                .iter()
                .map(|session| session.session_id.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            Ok(SessionLookup::Missing(format!(
                "Session prefix '{session_ref}' is ambiguous; matched: {candidates}. Provide a longer session_id."
            )))
        }
    }
}

fn resolve_anchor_message(
    connection: &Connection,
    session_id: &str,
    anchor_ref: &str,
    snippet_chars: usize,
) -> Result<Option<SessionMessageView>, rusqlite::Error> {
    if let Some(message) = connection
        .query_row(
            "SELECT id,seq,role,content,timestamp,tool_calls,tool_name,tool_call_id,tool_args
             FROM messages WHERE session_id=?1 AND id=?2",
            params![session_id, anchor_ref],
            |row| map_message_view(row, snippet_chars, true),
        )
        .optional()?
    {
        return Ok(Some(message));
    }
    let numeric = anchor_ref
        .trim()
        .strip_prefix("seq:")
        .or_else(|| anchor_ref.trim().strip_prefix('#'))
        .unwrap_or(anchor_ref.trim());
    if let Ok(seq) = numeric.parse::<i64>() {
        return connection
            .query_row(
                "SELECT id,seq,role,content,timestamp,tool_calls,tool_name,tool_call_id,tool_args
                 FROM messages WHERE session_id=?1 AND seq=?2",
                params![session_id, seq],
                |row| map_message_view(row, snippet_chars, true),
            )
            .optional();
    }
    Ok(None)
}

fn append_role_filter(
    clauses: &mut Vec<String>,
    values: &mut Vec<Box<dyn rusqlite::ToSql>>,
    role_filter: &[String],
    column: &str,
) {
    if role_filter.is_empty() {
        return;
    }
    let placeholders = (0..role_filter.len())
        .map(|_| "?")
        .collect::<Vec<_>>()
        .join(",");
    clauses.push(format!("{column} IN ({placeholders})"));
    for role in role_filter {
        values.push(Box::new(role.clone()));
    }
}

fn map_session_summary(row: &rusqlite::Row<'_>) -> Result<SessionSummary, rusqlite::Error> {
    Ok(SessionSummary {
        session_id: row.get(0)?,
        project: row.get(1)?,
        cwd: row.get(2)?,
        source: row.get(3)?,
        parent_session_id: row.get(4)?,
        title: row.get(5)?,
        started_at: row.get(6)?,
        ended_at: row.get(7)?,
        message_count: usize::try_from(row.get::<_, i64>(8)?).unwrap_or(0),
    })
}

fn map_message_view(
    row: &rusqlite::Row<'_>,
    snippet_chars: usize,
    is_anchor: bool,
) -> Result<SessionMessageView, rusqlite::Error> {
    let content: String = row.get(3)?;
    let tool_calls = parse_tool_calls_json(row.get::<_, Option<String>>(5)?);
    let tool_args: Option<String> = row.get(8)?;
    let preview_source = if content.trim().is_empty() {
        tool_args.as_deref().unwrap_or_default()
    } else {
        content.as_str()
    };
    Ok(SessionMessageView {
        id: row.get(0)?,
        seq: row.get(1)?,
        role: row.get(2)?,
        snippet: clip(preview_source, snippet_chars),
        content,
        timestamp: row.get(4)?,
        tool_calls,
        tool_name: row.get(6)?,
        tool_call_id: row.get(7)?,
        tool_args,
        is_anchor,
    })
}

fn parse_tool_calls_json(raw: Option<String>) -> Vec<String> {
    raw.and_then(|value| serde_json::from_str::<Vec<String>>(&value).ok())
        .unwrap_or_default()
}

fn as_sql_refs(values: &[Box<dyn rusqlite::ToSql>]) -> Vec<&dyn rusqlite::ToSql> {
    values
        .iter()
        .map(|value| value.as_ref() as &dyn rusqlite::ToSql)
        .collect()
}

pub(crate) fn clip(value: &str, maximum: usize) -> String {
    let count = char_len(value);
    if count <= maximum {
        return value.to_string();
    }
    let retained = maximum.saturating_sub(1);
    format!("{}…", char_prefix(value, retained))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::index::SearchIndex;

    fn write_jsonl(path: &std::path::Path, lines: &[serde_json::Value]) {
        let body = lines
            .iter()
            .map(serde_json::Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(path, body).expect("write session jsonl");
    }

    fn seed_four_shape_index(dir: &std::path::Path) -> SearchIndex {
        let sessions_dir = dir.join("sessions");
        fs::create_dir_all(&sessions_dir).expect("create sessions dir");

        // Parent session (root of a lineage)
        write_jsonl(
            &sessions_dir.join("parent.jsonl"),
            &[
                serde_json::json!({
                    "type": "session",
                    "id": "sess-alpha-001",
                    "timestamp": "2026-05-01T09:00:00Z",
                    "cwd": "/work/alpha",
                    "source": "cli"
                }),
                serde_json::json!({
                    "type": "message",
                    "id": "a-m0",
                    "timestamp": "2026-05-01T09:00:01Z",
                    "message": {"role": "user", "content": "Investigate quantum_flux failure"}
                }),
                serde_json::json!({
                    "type": "message",
                    "id": "a-m1",
                    "timestamp": "2026-05-01T09:00:02Z",
                    "message": {
                        "role": "assistant",
                        "content": [
                            {"type": "text", "text": "Checking build script"},
                            {"type": "toolCall", "name": "bash", "arguments": {"command": "cargo check --features plasma_core"}}
                        ]
                    }
                }),
                serde_json::json!({
                    "type": "message",
                    "id": "a-m2",
                    "timestamp": "2026-05-01T09:00:03Z",
                    "message": {
                        "role": "toolResult",
                        "toolName": "bash",
                        "toolCallId": "tc-1",
                        "content": [{"type": "text", "text": "stderr: missing_symbol_zeta in module"}]
                    }
                }),
                serde_json::json!({
                    "type": "message",
                    "id": "a-m3",
                    "timestamp": "2026-05-01T09:00:04Z",
                    "message": {"role": "assistant", "content": [{"type": "text", "text": "Fixed quantum_flux import"}]}
                }),
                serde_json::json!({
                    "type": "message",
                    "id": "a-m4",
                    "timestamp": "2026-05-01T09:00:05Z",
                    "message": {"role": "user", "content": "Great, ship it"}
                }),
            ],
        );

        // Child session continuing parent (same lineage)
        write_jsonl(
            &sessions_dir.join("child.jsonl"),
            &[
                serde_json::json!({
                    "type": "session",
                    "id": "sess-alpha-002",
                    "parentSession": "sess-alpha-001",
                    "timestamp": "2026-05-02T09:00:00Z",
                    "cwd": "/work/alpha",
                    "source": "cli"
                }),
                serde_json::json!({
                    "type": "message",
                    "id": "c-m0",
                    "timestamp": "2026-05-02T09:00:01Z",
                    "message": {"role": "user", "content": "Follow-up on quantum_flux benchmark"}
                }),
            ],
        );

        // Separate project & source
        write_jsonl(
            &sessions_dir.join("beta.jsonl"),
            &[
                serde_json::json!({
                    "type": "session",
                    "id": "sess-beta-001",
                    "timestamp": "2026-05-03T12:00:00Z",
                    "cwd": "/work/beta",
                    "source": "web",
                    "title": "Beta deployment review"
                }),
                serde_json::json!({
                    "type": "message",
                    "id": "b-m0",
                    "timestamp": "2026-05-03T12:00:01Z",
                    "message": {"role": "user", "content": "部署 checklist 检查"}
                }),
            ],
        );

        let index = SearchIndex::new(dir.join("sessions.db"), vec![sessions_dir])
            .expect("create search index");
        let stats = index.backfill_sessions(None).expect("backfill sessions");
        assert_eq!(stats.sessions_indexed, 3);
        index
    }

    #[test]
    fn four_shape_browse_discovery_read_and_scroll_work_end_to_end() {
        let dir = tempfile::tempdir().expect("tempdir");
        let index = seed_four_shape_index(dir.path());

        // 1. Browse mode: newest first, filterable by source/project, paginated
        match index
            .query_sessions(&SessionQuery::default())
            .expect("browse all")
        {
            SessionQueryResult::Browse {
                total_sessions,
                sessions,
                ..
            } => {
                assert_eq!(total_sessions, 3);
                assert_eq!(sessions[0].session_id, "sess-beta-001");
                assert_eq!(sessions[0].source, "web");
                assert_eq!(sessions[0].title.as_deref(), Some("Beta deployment review"));
                assert_eq!(sessions[1].session_id, "sess-alpha-002");
                assert_eq!(
                    sessions[1].parent_session_id.as_deref(),
                    Some("sess-alpha-001")
                );
                assert_eq!(sessions[2].session_id, "sess-alpha-001");
                assert_eq!(
                    sessions[2].title.as_deref(),
                    Some("Investigate quantum_flux failure")
                );
            }
            other => panic!("expected Browse, got {other:?}"),
        }

        match index
            .query_sessions(&SessionQuery {
                source: Some("web".to_string()),
                ..SessionQuery::default()
            })
            .expect("browse by source")
        {
            SessionQueryResult::Browse { sessions, .. } => {
                assert_eq!(sessions.len(), 1);
                assert_eq!(sessions[0].session_id, "sess-beta-001");
            }
            other => panic!("expected Browse, got {other:?}"),
        }

        // 2. Discovery mode: lineage deduplication across child -> parent
        match index
            .query_sessions(&SessionQuery {
                query: Some("quantum_flux".to_string()),
                ..SessionQuery::default()
            })
            .expect("discovery lineage dedup")
        {
            SessionQueryResult::Discovery {
                hits,
                deduplicated_sessions,
                ..
            } => {
                assert_eq!(hits.len(), 1);
                assert_eq!(hits[0].session_id, "sess-alpha-002");
                assert_eq!(hits[0].match_count_in_lineage, 3);
                assert_eq!(deduplicated_sessions, 2);
            }
            other => panic!("expected Discovery, got {other:?}"),
        }

        // Discovery matches tool_args AND tool role outputs
        match index
            .query_sessions(&SessionQuery {
                query: Some("plasma_core".to_string()),
                ..SessionQuery::default()
            })
            .expect("discovery tool_args")
        {
            SessionQueryResult::Discovery { hits, .. } => {
                assert_eq!(hits.len(), 1);
                assert_eq!(hits[0].message_id, "a-m1");
                assert_eq!(hits[0].tool_calls, vec!["bash"]);
            }
            other => panic!("expected Discovery, got {other:?}"),
        }

        match index
            .query_sessions(&SessionQuery {
                query: Some("missing_symbol_zeta".to_string()),
                role_filter: parse_role_filter("tool").expect("parse tool role"),
                ..SessionQuery::default()
            })
            .expect("discovery tool result")
        {
            SessionQueryResult::Discovery { hits, .. } => {
                assert_eq!(hits.len(), 1);
                assert_eq!(hits[0].message_id, "a-m2");
                assert_eq!(hits[0].role, "tool");
                assert_eq!(hits[0].tool_name.as_deref(), Some("bash"));
            }
            other => panic!("expected Discovery, got {other:?}"),
        }

        // Short CJK LIKE fallback
        match index
            .query_sessions(&SessionQuery {
                query: Some("部署".to_string()),
                ..SessionQuery::default()
            })
            .expect("short cjk discovery")
        {
            SessionQueryResult::Discovery { hits, .. } => {
                assert_eq!(hits.len(), 1);
                assert_eq!(hits[0].session_id, "sess-beta-001");
            }
            other => panic!("expected Discovery, got {other:?}"),
        }

        // 3. Read mode: prefix + @session: resolution, pagination, role_filter
        match index
            .query_sessions(&SessionQuery {
                session_id: Some("@session:sess-alpha-001".to_string()),
                role_filter: parse_role_filter("user,tool").expect("parse roles"),
                offset: 0,
                limit: 2,
                ..SessionQuery::default()
            })
            .expect("read filtered")
        {
            SessionQueryResult::Read {
                total_messages,
                messages,
                ..
            } => {
                assert_eq!(total_messages, 3);
                assert_eq!(messages.len(), 2);
                assert_eq!(messages[0].id, "a-m0");
                assert_eq!(messages[1].id, "a-m2");
                assert_eq!(messages[1].role, "tool");
            }
            other => panic!("expected Read, got {other:?}"),
        }

        // Ambiguous prefix returns helpful NotFound
        match index
            .query_sessions(&SessionQuery {
                session_id: Some("sess-alpha".to_string()),
                ..SessionQuery::default()
            })
            .expect("ambiguous prefix")
        {
            SessionQueryResult::NotFound { message } => {
                assert!(message.contains("ambiguous"));
            }
            other => panic!("expected NotFound, got {other:?}"),
        }

        // 4. Scroll mode: around message ID and around numeric seq with prev/next cursors
        match index
            .query_sessions(&SessionQuery {
                session_id: Some("sess-alpha-001".to_string()),
                around_message_id: Some("a-m2".to_string()),
                window: 1,
                ..SessionQuery::default()
            })
            .expect("scroll around id")
        {
            SessionQueryResult::Scroll {
                anchor_message_id,
                anchor_seq,
                messages,
                has_before,
                has_after,
                prev_anchor,
                next_anchor,
                ..
            } => {
                assert_eq!(anchor_message_id, "a-m2");
                assert_eq!(anchor_seq, 2);
                let ids: Vec<&str> = messages.iter().map(|m| m.id.as_str()).collect();
                assert_eq!(ids, vec!["a-m1", "a-m2", "a-m3"]);
                assert!(!messages[0].is_anchor);
                assert!(messages[1].is_anchor);
                assert!(!messages[2].is_anchor);
                assert!(has_before);
                assert!(has_after);
                assert_eq!(prev_anchor.as_deref(), Some("a-m0"));
                assert_eq!(next_anchor.as_deref(), Some("a-m4"));
            }
            other => panic!("expected Scroll, got {other:?}"),
        }

        // Scroll by numeric seq
        match index
            .query_sessions(&SessionQuery {
                session_id: Some("sess-alpha-001".to_string()),
                around_message_id: Some("0".to_string()),
                window: 2,
                ..SessionQuery::default()
            })
            .expect("scroll around seq")
        {
            SessionQueryResult::Scroll {
                anchor_message_id,
                has_before,
                has_after,
                messages,
                ..
            } => {
                assert_eq!(anchor_message_id, "a-m0");
                assert!(!has_before);
                assert!(has_after);
                assert_eq!(messages.len(), 3);
            }
            other => panic!("expected Scroll, got {other:?}"),
        }
    }
}
