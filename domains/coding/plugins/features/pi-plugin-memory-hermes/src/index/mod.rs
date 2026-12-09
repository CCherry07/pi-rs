//! Tier 2 derived SQLite search index (memory mirror + session FTS5 + raw anchor search).

pub(crate) mod anchor_search;
pub(crate) mod memory_mirror;
pub(crate) mod session_query;
pub(crate) mod session_store;
mod sqlite;

use std::path::PathBuf;

use pi_core::AbortSignal;
use pi_plugin::SessionSnapshot;

use crate::model::{MemoryIndexRecord, StoreError};
use sqlite::SqliteEngine;

pub(crate) use memory_mirror::{MemoryMirrorSync, MemorySearchHit, MemorySearchOptions};
pub(crate) use session_query::{
    SessionMessageView, SessionQuery, SessionQueryResult, parse_role_filter,
};
pub(crate) use session_store::{BulkIndexResult, SessionStats};

#[derive(Debug, Clone)]
pub(crate) struct SearchIndex {
    engine: SqliteEngine,
}

impl SearchIndex {
    pub(crate) fn new(path: PathBuf, session_roots: Vec<PathBuf>) -> Result<Self, StoreError> {
        Ok(Self {
            engine: SqliteEngine::new(path, session_roots)?,
        })
    }

    pub(crate) fn session_roots(&self) -> &[PathBuf] {
        self.engine.session_roots()
    }

    pub(crate) fn sync_memories(
        &self,
        records: &[MemoryIndexRecord],
    ) -> Result<MemoryMirrorSync, StoreError> {
        memory_mirror::sync_memories(&self.engine, records)
    }

    pub(crate) fn search_memories(
        &self,
        query: &str,
        options: &MemorySearchOptions,
    ) -> Result<Vec<MemorySearchHit>, StoreError> {
        memory_mirror::search_memories(&self.engine, query, options)
    }

    pub(crate) fn indexed_memory_count(&self) -> Result<usize, StoreError> {
        memory_mirror::indexed_memory_count(&self.engine)
    }

    pub(crate) fn query_sessions(
        &self,
        request: &SessionQuery,
    ) -> Result<SessionQueryResult, StoreError> {
        session_query::query_sessions(&self.engine, request)
    }

    pub(crate) fn index_snapshot(&self, snapshot: &SessionSnapshot) -> Result<usize, StoreError> {
        self.index_snapshot_cancellable(snapshot, &[])
    }

    pub(crate) fn index_snapshot_cancellable(
        &self,
        snapshot: &SessionSnapshot,
        cancellation: &[AbortSignal],
    ) -> Result<usize, StoreError> {
        session_store::index_snapshot_cancellable(&self.engine, snapshot, cancellation)
    }

    pub(crate) fn backfill_sessions(
        &self,
        max_files_to_index: Option<usize>,
    ) -> Result<BulkIndexResult, StoreError> {
        self.backfill_sessions_cancellable(max_files_to_index, &[])
    }

    pub(crate) fn backfill_sessions_cancellable(
        &self,
        max_files_to_index: Option<usize>,
        cancellation: &[AbortSignal],
    ) -> Result<BulkIndexResult, StoreError> {
        session_store::backfill_sessions_cancellable(&self.engine, max_files_to_index, cancellation)
    }

    pub(crate) fn needs_backfill_cancellable(
        &self,
        cancellation: &[AbortSignal],
    ) -> Result<bool, StoreError> {
        session_store::needs_backfill_cancellable(&self.engine, cancellation)
    }

    pub(crate) fn session_file_inventory(&self) -> (usize, usize) {
        session_store::session_file_inventory(&self.engine)
    }

    pub(crate) fn session_stats(&self) -> Result<SessionStats, StoreError> {
        session_store::session_stats(&self.engine)
    }

    pub(crate) fn checkpoint(&self) -> Result<(), StoreError> {
        self.engine.checkpoint()
    }
}
