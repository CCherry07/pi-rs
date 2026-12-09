//! SQLite mirror synchronization and full-text search for Tier 1 Markdown memories.

use rusqlite::{Connection, OptionalExtension, params};

use super::sqlite::{
    SqliteEngine, collect_terms, escape_like, has_explicit_operator, is_fts_error,
    is_short_cjk_literal, normalize_fts_query, quote_terms,
};
use crate::model::{MemoryCategory, MemoryIndexRecord, MemoryTarget, StoreError};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MemorySearchOptions {
    pub(crate) project: Option<Option<String>>,
    pub(crate) target: Option<MemoryTarget>,
    pub(crate) category: Option<MemoryCategory>,
    pub(crate) limit: usize,
}

impl Default for MemorySearchOptions {
    fn default() -> Self {
        Self {
            project: None,
            target: None,
            category: None,
            limit: 10,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MemorySearchHit {
    pub(crate) id: i64,
    pub(crate) project: Option<String>,
    pub(crate) target: MemoryTarget,
    pub(crate) category: Option<MemoryCategory>,
    pub(crate) content: String,
    pub(crate) failure_reason: Option<String>,
    pub(crate) tool_state: Option<String>,
    pub(crate) corrected_to: Option<String>,
    pub(crate) created: String,
    pub(crate) last_referenced: String,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct MemoryMirrorSync {
    pub(crate) imported: usize,
    pub(crate) skipped: usize,
    pub(crate) removed: usize,
    pub(crate) mirrored_projects: Vec<String>,
}

pub(crate) fn sync_memories(
    engine: &SqliteEngine,
    records: &[MemoryIndexRecord],
) -> Result<MemoryMirrorSync, StoreError> {
    let _write = engine.lock_writes();
    let mut connection = engine.open_uncoordinated()?;
    let transaction = connection.transaction()?;
    let mirrored_projects = {
        let mut statement = transaction.prepare(
            "SELECT DISTINCT project FROM memories WHERE project IS NOT NULL AND target='memory' ORDER BY project",
        )?;
        statement
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?
    };
    let mut sync = MemoryMirrorSync {
        mirrored_projects,
        ..MemoryMirrorSync::default()
    };
    let mut desired = std::collections::HashSet::new();
    for record in records {
        let target = record.target.index_target();
        let category = record.category.map(MemoryCategory::as_str);
        let content = record.content.trim();
        let identity = (
            record.project.clone(),
            target.to_string(),
            category.map(str::to_string),
            content.to_string(),
        );
        desired.insert(identity);
        let existing = transaction
            .query_row(
                "SELECT id,created,last_referenced,category,failure_reason,tool_state,corrected_to
                 FROM memories
                 WHERE target=?1
                   AND ((project IS NULL AND ?2 IS NULL) OR project=?2)
                   AND ((category IS NULL AND ?3 IS NULL) OR category=?3)
                   AND content=?4
                 ORDER BY id ASC LIMIT 1",
                params![target, record.project, category, content],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, Option<String>>(3)?,
                        row.get::<_, Option<String>>(4)?,
                        row.get::<_, Option<String>>(5)?,
                        row.get::<_, Option<String>>(6)?,
                    ))
                },
            )
            .optional()?;
        if let Some((id, created, last_referenced, old_category, reason, state, corrected)) =
            existing
        {
            sync.skipped = sync.skipped.saturating_add(1);
            transaction.execute(
                "UPDATE memories SET category=?1,failure_reason=?2,tool_state=?3,corrected_to=?4,created=?5,last_referenced=?6 WHERE id=?7",
                params![
                    old_category.or_else(|| category.map(str::to_string)),
                    reason.or_else(|| record.failure_reason.clone()),
                    state.or_else(|| record.tool_state.clone()),
                    corrected.or_else(|| record.corrected_to.clone()),
                    created.min(record.created.clone()),
                    last_referenced.max(record.last_referenced.clone()),
                    id,
                ],
            )?;
        } else {
            sync.imported = sync.imported.saturating_add(1);
            transaction.execute(
                "INSERT INTO memories(project,target,category,content,failure_reason,tool_state,corrected_to,created,last_referenced) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",
                params![
                    record.project,
                    target,
                    category,
                    content,
                    record.failure_reason,
                    record.tool_state,
                    record.corrected_to,
                    record.created,
                    record.last_referenced,
                ],
            )?;
        }
    }
    let rows = {
        let mut statement = transaction
            .prepare("SELECT id,project,target,category,content FROM memories ORDER BY id ASC")?;
        statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, String>(4)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?
    };
    let mut retained = std::collections::HashSet::new();
    for (id, project, target, category, content) in rows {
        let identity = (project, target, category, content.trim().to_string());
        if !desired.contains(&identity) || !retained.insert(identity) {
            sync.removed = sync.removed.saturating_add(
                transaction.execute("DELETE FROM memories WHERE id=?1", params![id])?,
            );
        }
    }
    transaction.commit()?;
    Ok(sync)
}

pub(crate) fn search_memories(
    engine: &SqliteEngine,
    query: &str,
    options: &MemorySearchOptions,
) -> Result<Vec<MemorySearchHit>, StoreError> {
    if query.trim().is_empty() {
        return Ok(Vec::new());
    }
    let connection = engine.open()?;
    let normalized = normalize_fts_query(query, false);
    let mut parse_failed = false;
    let exact = match run_memory_search(&connection, &normalized, options) {
        Ok(rows) => rows,
        Err(error) if is_fts_error(&error) => {
            parse_failed = true;
            Vec::new()
        }
        Err(error) => return Err(error.into()),
    };
    if !exact.is_empty() {
        return Ok(exact);
    }
    if is_short_cjk_literal(query) {
        return like_memory_search(&connection, &[query.trim().to_string()], options)
            .map_err(Into::into);
    }
    if parse_failed {
        let natural = normalize_fts_query(query, true);
        if natural.is_empty() || natural == normalized {
            return Ok(Vec::new());
        }
        let terms = collect_terms(query);
        let rows = run_memory_search(&connection, &natural, options).unwrap_or_default();
        if !rows.is_empty() {
            return Ok(rows);
        }
        if terms.len() > 1 {
            let fallback = quote_terms(&terms, " OR ");
            if fallback != natural {
                return run_memory_search(&connection, &fallback, options).map_err(Into::into);
            }
        }
        return Ok(rows);
    }
    if has_explicit_operator(query) {
        return Ok(exact);
    }
    let terms = collect_terms(query);
    if terms.len() > 1 {
        let fallback = quote_terms(&terms, " OR ");
        if let Ok(rows) = run_memory_search(&connection, &fallback, options)
            && !rows.is_empty()
        {
            return Ok(rows);
        }
    }
    Ok(exact)
}

pub(crate) fn indexed_memory_count(engine: &SqliteEngine) -> Result<usize, StoreError> {
    let connection = engine.open()?;
    let count = connection.query_row("SELECT COUNT(*) FROM memories", [], |row| {
        row.get::<_, i64>(0)
    })?;
    Ok(usize::try_from(count).unwrap_or(usize::MAX))
}

fn run_memory_search(
    connection: &Connection,
    query: &str,
    options: &MemorySearchOptions,
) -> Result<Vec<MemorySearchHit>, rusqlite::Error> {
    let (where_clause, mut values) = memory_filters(options);
    let sql = format!(
        "SELECT m.id,m.project,m.target,m.category,m.content,m.failure_reason,m.tool_state,m.corrected_to,m.created,m.last_referenced FROM memories m WHERE m.id IN (SELECT rowid FROM memory_fts WHERE memory_fts MATCH ?) {where_clause} ORDER BY m.last_referenced DESC LIMIT ?"
    );
    let mut parameters: Vec<Box<dyn rusqlite::ToSql>> = vec![Box::new(query.to_string())];
    parameters.append(&mut values);
    parameters.push(Box::new(options.limit.min(20) as i64));
    query_memory_rows(connection, &sql, parameters)
}

fn like_memory_search(
    connection: &Connection,
    terms: &[String],
    options: &MemorySearchOptions,
) -> Result<Vec<MemorySearchHit>, rusqlite::Error> {
    if terms.is_empty() {
        return Ok(Vec::new());
    }
    let likes = (0..terms.len())
        .map(|_| "m.content LIKE ? ESCAPE '\\'")
        .collect::<Vec<_>>()
        .join(" OR ");
    let (filters, mut values) = memory_filters(options);
    let sql = format!(
        "SELECT m.id,m.project,m.target,m.category,m.content,m.failure_reason,m.tool_state,m.corrected_to,m.created,m.last_referenced FROM memories m WHERE ({likes}) {filters} ORDER BY m.last_referenced DESC LIMIT ?"
    );
    let mut parameters = terms
        .iter()
        .map(|term| Box::new(format!("%{}%", escape_like(term))) as Box<dyn rusqlite::ToSql>)
        .collect::<Vec<_>>();
    parameters.append(&mut values);
    parameters.push(Box::new(options.limit.min(20) as i64));
    query_memory_rows(connection, &sql, parameters)
}

fn memory_filters(options: &MemorySearchOptions) -> (String, Vec<Box<dyn rusqlite::ToSql>>) {
    let mut clauses = Vec::new();
    let mut values: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
    if let Some(project) = &options.project {
        match project {
            Some(project) => {
                clauses.push("m.project=?");
                values.push(Box::new(project.clone()));
            }
            None => clauses.push("m.project IS NULL"),
        }
    }
    if let Some(target) = options.target {
        if target == MemoryTarget::Project {
            clauses.push("m.target='memory' AND m.project IS NOT NULL");
        } else {
            clauses.push("m.target=?");
            values.push(Box::new(target.index_target().to_string()));
        }
    }
    if let Some(category) = options.category {
        clauses.push("m.category=?");
        values.push(Box::new(category.as_str().to_string()));
    }
    let clause = clauses
        .into_iter()
        .map(|clause| format!("AND {clause}"))
        .collect::<Vec<_>>()
        .join(" ");
    (clause, values)
}

fn query_memory_rows(
    connection: &Connection,
    sql: &str,
    values: Vec<Box<dyn rusqlite::ToSql>>,
) -> Result<Vec<MemorySearchHit>, rusqlite::Error> {
    let references = values
        .iter()
        .map(|value| value.as_ref() as &dyn rusqlite::ToSql)
        .collect::<Vec<_>>();
    let mut statement = connection.prepare(sql)?;
    statement
        .query_map(references.as_slice(), |row| {
            let project = row.get::<_, Option<String>>(1)?;
            let target = MemoryTarget::from_index_target(
                row.get::<_, String>(2)?.as_str(),
                project.is_some(),
            )
            .unwrap_or(MemoryTarget::Memory);
            let category = row
                .get::<_, Option<String>>(3)?
                .and_then(|value| MemoryCategory::parse(&value));
            Ok(MemorySearchHit {
                id: row.get(0)?,
                project,
                target,
                category,
                content: row.get(4)?,
                failure_reason: row.get(5)?,
                tool_state: row.get(6)?,
                corrected_to: row.get(7)?,
                created: row.get(8)?,
                last_referenced: row.get(9)?,
            })
        })?
        .collect()
}
