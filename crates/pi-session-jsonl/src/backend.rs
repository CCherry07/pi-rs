use std::any::Any;
use std::fs::OpenOptions;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use pi_session_store::{
    ForkRollbackGuard, HistoryError, LoadedSessionJournal, SessionBackendSpec, SessionHeader,
    SessionJournalBackend, SessionMutation, SessionStore, StagedSessionFork,
    encode_mutations_jsonl, write_json_line,
};

use crate::paths::{
    comparable_path, isolated_session_directory, isolated_session_path, sibling_session_path,
};
use crate::store::{
    file_modified_at, open_jsonl_handle, read_jsonl_mutations, sibling_temporary_path,
};
use crate::writer::JournalWriter;

/// First-party local `.jsonl` file implementation of [`SessionJournalBackend`],
/// preserving Pi v4 lazy first-message materialization, `same_file` verification,
/// atomic sibling-temp fork writes, and Coding's isolated child directory layout.
pub struct JsonlJournalBackend {
    path: PathBuf,
    state: JsonlBackendState,
}

enum JsonlBackendState {
    Deferred { encoded_mutations: Vec<u8> },
    Materialized(JournalWriter),
}

impl JsonlJournalBackend {
    /// Creates a deferred JSONL backend whose file is written only when
    /// [`SessionJournalBackend::materialize`] runs.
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

    /// Creates a lazy [`SessionBackendSpec`] backed by a deferred Pi v4 `.jsonl` file
    /// at `path`, pre-populated with canonical storage key and session file metadata.
    pub fn deferred_spec(path: impl Into<PathBuf>) -> SessionBackendSpec {
        let path = path.into();
        let storage_key = comparable_path(&path).to_string_lossy().into_owned();
        let path_for_factory = path.clone();
        SessionBackendSpec::new(move || Self::deferred(path_for_factory.clone()))
            .with_storage_key(storage_key)
            .with_session_file(path)
    }

    pub(crate) fn materialized(path: PathBuf, writer: JournalWriter) -> Self {
        Self {
            path,
            state: JsonlBackendState::Materialized(writer),
        }
    }

    pub(crate) fn write_fork_to_path(
        target_path: &Path,
        header: &SessionHeader,
        mutations: &[SessionMutation],
    ) -> Result<Self, HistoryError> {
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
        let encoded_mutations = encode_mutations_jsonl(mutations)?;
        let temporary = sibling_temporary_path(target_path);
        let result = (|| {
            let file = OpenOptions::new()
                .create(true)
                .truncate(true)
                .write(true)
                .open(&temporary)?;
            let mut file = BufWriter::with_capacity(64 * 1024, file);
            write_json_line(&mut file, header, 1)?;
            file.write_all(&encoded_mutations)?;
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
        Ok(Self::materialized(target_path.to_path_buf(), writer))
    }

    pub(crate) fn validate_staged_identity(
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
    pub(crate) fn test_writer_state(&self) -> (bool, usize) {
        match &self.state {
            JsonlBackendState::Materialized(writer) => (writer.has_handle(), writer.append_opens),
            JsonlBackendState::Deferred { .. } => (false, 0),
        }
    }

    #[cfg(test)]
    pub(crate) fn test_set_fail_sync(&mut self) {
        let JsonlBackendState::Materialized(writer) = &mut self.state else {
            panic!("expected materialized writer");
        };
        writer.fail_sync = true;
    }
}

impl SessionJournalBackend for JsonlJournalBackend {
    fn append_mutations(&mut self, mutations: &[SessionMutation]) -> Result<(), HistoryError> {
        let encoded_lines = encode_mutations_jsonl(mutations)?;
        match &mut self.state {
            JsonlBackendState::Materialized(writer) => {
                writer.append(&self.path, &encoded_lines)?;
                Ok(())
            }
            JsonlBackendState::Deferred { encoded_mutations } => {
                encoded_mutations.extend_from_slice(&encoded_lines);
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

    fn load(&mut self) -> Result<LoadedSessionJournal, HistoryError> {
        read_jsonl_mutations(&self.path)
    }

    fn storage_key(&self) -> Option<String> {
        Some(comparable_path(&self.path).to_string_lossy().into_owned())
    }

    fn session_file(&self) -> Option<&Path> {
        Some(&self.path)
    }

    fn modified_at_ms(&self) -> Result<Option<f64>, HistoryError> {
        if self.is_materialized() {
            file_modified_at(&self.path).map(Some)
        } else {
            Ok(None)
        }
    }

    fn fork_staged(
        &self,
        header: &SessionHeader,
        mutations: &[SessionMutation],
    ) -> Result<Option<StagedSessionFork>, HistoryError> {
        if !self.is_materialized() {
            return Err(HistoryError::Storage(
                "session has not been saved yet; wait for the first assistant response".to_string(),
            ));
        }
        let target_path = sibling_session_path(&self.path, &header.id);
        let backend = Self::write_fork_to_path(&target_path, header, mutations)?;
        let rollback_path = target_path.clone();
        let rollback = ForkRollbackGuard::new(move || {
            let _ = std::fs::remove_file(&rollback_path);
        });
        Ok(Some(StagedSessionFork {
            backend: Box::new(backend),
            rollback,
        }))
    }

    fn allocate_sibling_backend_spec(
        &self,
        new_session_id: &str,
    ) -> Result<Option<SessionBackendSpec>, HistoryError> {
        let sibling = sibling_session_path(&self.path, new_session_id);
        Ok(Some(Self::deferred_spec(sibling)))
    }

    fn spawn_isolated_backend_spec(
        &self,
        child_session_id: &str,
    ) -> Result<Option<SessionBackendSpec>, HistoryError> {
        let child_path = isolated_session_path(&self.path, child_session_id);
        Ok(Some(Self::deferred_spec(child_path)))
    }

    fn validate_isolated_child_locator(&self, locator: &str) -> Result<String, HistoryError> {
        let expected_directory = comparable_path(&isolated_session_directory(&self.path));
        let candidate = comparable_path(Path::new(locator));
        if candidate.parent() != Some(expected_directory.as_path()) {
            return Err(HistoryError::Storage(format!(
                "restored child path must be directly inside {}",
                expected_directory.display()
            )));
        }
        Ok(candidate.to_string_lossy().into_owned())
    }

    fn open_isolated_child(&self, locator: &str) -> Result<SessionStore, HistoryError> {
        let _ = self.validate_isolated_child_locator(locator)?;
        open_jsonl_handle(locator)
    }

    fn retire_for_rollback(&mut self) {
        if let JsonlBackendState::Materialized(writer) = &mut self.state {
            writer.retire();
        }
    }

    fn as_any(&self) -> Option<&dyn Any> {
        Some(self)
    }

    fn as_any_mut(&mut self) -> Option<&mut dyn Any> {
        Some(self)
    }
}
