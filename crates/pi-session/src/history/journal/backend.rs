use std::fs::OpenOptions;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use crate::history::{HistoryError, SessionHeader};

use super::jsonl::{file_modified_at, sibling_temporary_path, write_json_line};
use super::writer::JournalWriter;

/// Durable mutation sink for a session journal.
///
/// When [`crate::SessionStore`] is constructed without a backend (`None`), history
/// lives purely in memory with no filesystem paths, lockfiles, or mode flags.
/// Hosts that persist sessions (such as Coding's local `.jsonl` files or a server's
/// database/object store) attach an implementation of this trait.
pub trait SessionJournalBackend: Send {
    /// Appends newly committed v4 JSONL mutation lines (`\n`-terminated UTF-8 bytes).
    fn append_encoded(&mut self, encoded_lines: &[u8]) -> Result<(), HistoryError>;

    /// Flushes deferred state on the first user or assistant turn (`materialize`).
    /// Returns `Ok(true)` when this call newly materialized external storage.
    fn materialize(&mut self, header: &SessionHeader) -> Result<bool, HistoryError> {
        let _ = header;
        Ok(false)
    }

    /// Whether [`Self::materialize`] has already materialized external storage
    /// (or the backend was opened already materialized).
    fn is_materialized(&self) -> bool {
        true
    }

    /// Optional local filesystem path for file-backed journals.
    fn filesystem_path(&self) -> Option<&Path> {
        None
    }

    /// Optional modified timestamp (`ms` since UNIX epoch) reported in metadata queries.
    fn modified_at_ms(&self) -> Result<Option<f64>, HistoryError> {
        Ok(None)
    }

    /// Creates a forked backend when `/fork` or `/clone` branches a persistent session.
    /// Non-file backends may return `Ok(None)` to fork into an ephemeral in-memory store,
    /// or return a new backend populated with `header` and `encoded_mutations`.
    fn fork_backend(
        &self,
        target_path: &Path,
        header: &SessionHeader,
        encoded_mutations: &[u8],
    ) -> Result<Option<Box<dyn SessionJournalBackend>>, HistoryError> {
        let _ = (target_path, header, encoded_mutations);
        Ok(None)
    }

    /// Permanently retires open handles before an unpublished staged file is removed.
    fn retire_for_rollback(&mut self) {}

    /// Validates staged file identity for atomic session import/switch.
    fn validate_staged_identity(
        &self,
        expected_identity: &same_file::Handle,
    ) -> Result<(), HistoryError> {
        let _ = expected_identity;
        Err(HistoryError::Storage(
            "staged session writer is not backed by a materialized file".to_string(),
        ))
    }

    #[cfg(test)]
    fn test_writer_state(&self) -> (bool, usize) {
        (false, 0)
    }

    #[cfg(test)]
    fn test_set_fail_sync(&mut self) {
        panic!("backend does not support test_set_fail_sync");
    }
}

/// First-party local `.jsonl` file implementation of [`SessionJournalBackend`],
/// preserving Pi v4 lazy first-message materialization, `same_file` verification,
/// and atomic sibling-temp fork writes.
pub struct JsonlJournalBackend {
    path: PathBuf,
    state: JsonlBackendState,
}

enum JsonlBackendState {
    Deferred { encoded_mutations: Vec<u8> },
    Materialized(JournalWriter),
}

impl JsonlJournalBackend {
    /// Creates a deferred JSONL backend whose file is written only when [`SessionJournalBackend::materialize`] runs.
    pub fn deferred(path: impl Into<PathBuf>) -> Result<Self, HistoryError> {
        let path = path.into();
        if path.exists() {
            return Err(HistoryError::AlreadyExists(path.display().to_string()));
        }
        Ok(Self {
            path,
            state: JsonlBackendState::Deferred {
                encoded_mutations: Vec::new(),
            },
        })
    }

    pub(super) fn materialized(path: PathBuf, writer: JournalWriter) -> Self {
        Self {
            path,
            state: JsonlBackendState::Materialized(writer),
        }
    }
}

impl SessionJournalBackend for JsonlJournalBackend {
    fn append_encoded(&mut self, encoded_lines: &[u8]) -> Result<(), HistoryError> {
        match &mut self.state {
            JsonlBackendState::Materialized(writer) => {
                writer.append(&self.path, encoded_lines)?;
                Ok(())
            }
            JsonlBackendState::Deferred { encoded_mutations } => {
                encoded_mutations.extend_from_slice(encoded_lines);
                Ok(())
            }
        }
    }

    fn materialize(&mut self, header: &SessionHeader) -> Result<bool, HistoryError> {
        let JsonlBackendState::Deferred { encoded_mutations } = &self.state else {
            return Ok(false);
        };
        if let Some(parent) = self.path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let mut created = false;
        let result = (|| {
            let mut file = OpenOptions::new()
                .create_new(true)
                .append(true)
                .open(&self.path)?;
            created = true;
            write_json_line(&mut file, header, 1)?;
            file.write_all(encoded_mutations)?;
            file.sync_all()?;
            Ok::<_, HistoryError>(JournalWriter::created(file)?)
        })();
        match result {
            Ok(writer) => {
                self.state = JsonlBackendState::Materialized(writer);
                Ok(true)
            }
            Err(error) => {
                if created {
                    let _ = std::fs::remove_file(&self.path);
                }
                Err(error)
            }
        }
    }

    fn is_materialized(&self) -> bool {
        matches!(self.state, JsonlBackendState::Materialized(_))
    }

    fn filesystem_path(&self) -> Option<&Path> {
        Some(&self.path)
    }

    fn modified_at_ms(&self) -> Result<Option<f64>, HistoryError> {
        if self.is_materialized() {
            file_modified_at(&self.path).map(Some)
        } else {
            Ok(None)
        }
    }

    fn fork_backend(
        &self,
        target_path: &Path,
        header: &SessionHeader,
        encoded_mutations: &[u8],
    ) -> Result<Option<Box<dyn SessionJournalBackend>>, HistoryError> {
        if !self.is_materialized() {
            return Err(HistoryError::Storage(
                "session has not been saved yet; wait for the first assistant response".to_string(),
            ));
        }
        if target_path.exists() {
            return Err(HistoryError::AlreadyExists(
                target_path.display().to_string(),
            ));
        }
        if let Some(parent) = target_path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let temporary = sibling_temporary_path(target_path);
        let result = (|| {
            let file = OpenOptions::new()
                .create(true)
                .truncate(true)
                .write(true)
                .open(&temporary)?;
            let mut file = BufWriter::with_capacity(64 * 1024, file);
            write_json_line(&mut file, header, 1)?;
            file.write_all(encoded_mutations)?;
            file.flush()?;
            file.get_ref().sync_all()?;
            drop(file);
            std::fs::rename(&temporary, target_path)?;
            Ok::<(), HistoryError>(())
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&temporary);
        }
        result?;
        let writer = JournalWriter::unopened(target_path)?;
        Ok(Some(Box::new(Self::materialized(
            target_path.to_path_buf(),
            writer,
        ))))
    }

    fn retire_for_rollback(&mut self) {
        if let JsonlBackendState::Materialized(writer) = &mut self.state {
            writer.retire();
        }
    }

    fn validate_staged_identity(
        &self,
        expected_identity: &same_file::Handle,
    ) -> Result<(), HistoryError> {
        let JsonlBackendState::Materialized(writer) = &self.state else {
            return Err(HistoryError::Storage(
                "staged session writer is not materialized".to_string(),
            ));
        };
        writer.validate_staged_identity(&self.path, expected_identity)?;
        Ok(())
    }

    #[cfg(test)]
    fn test_writer_state(&self) -> (bool, usize) {
        match &self.state {
            JsonlBackendState::Materialized(writer) => (writer.has_handle(), writer.append_opens),
            JsonlBackendState::Deferred { .. } => (false, 0),
        }
    }

    #[cfg(test)]
    fn test_set_fail_sync(&mut self) {
        let JsonlBackendState::Materialized(writer) = &mut self.state else {
            panic!("expected materialized writer");
        };
        writer.fail_sync = true;
    }
}
