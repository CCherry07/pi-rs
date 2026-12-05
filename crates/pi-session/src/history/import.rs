//! Non-destructive staging for native v4 session journals.

use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};

use crate::history::{HistoryError, SessionStore};

#[derive(Debug)]
struct OwnedDestination {
    path: PathBuf,
    identity: Option<same_file::Handle>,
}

impl OwnedDestination {
    fn create(path: &Path) -> Result<(File, Self), HistoryError> {
        Self::create_with_identity(path, same_file::Handle::from_file)
    }

    fn create_with_identity(
        path: &Path,
        identify: impl FnOnce(File) -> std::io::Result<same_file::Handle>,
    ) -> Result<(File, Self), HistoryError> {
        let file = match OpenOptions::new()
            .create_new(true)
            .read(true)
            .append(true)
            .open(path)
        {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                return Err(HistoryError::AlreadyExists(path.display().to_string()));
            }
            Err(error) => return Err(error.into()),
        };
        let identity = match file.try_clone().and_then(identify) {
            Ok(identity) => identity,
            Err(error) => {
                // The identity probe consumed only a clone. Use the original
                // handle for one fail-closed cleanup attempt; if even that
                // identity read fails, never remove an unverified pathname.
                if let Ok(identity) = same_file::Handle::from_file(file) {
                    let _ = remove_file_if_owned(path, identity);
                }
                return Err(error.into());
            }
        };
        Ok((
            file,
            Self {
                path: path.to_path_buf(),
                identity: Some(identity),
            },
        ))
    }

    fn identity(&self) -> &same_file::Handle {
        self.identity
            .as_ref()
            .expect("owned destination identity is available until disarmed")
    }

    fn disarm(mut self) -> same_file::Handle {
        self.identity
            .take()
            .expect("owned destination identity is available until disarmed")
    }
}

impl Drop for OwnedDestination {
    fn drop(&mut self) {
        if let Some(identity) = self.identity.take() {
            let _ = remove_file_if_owned(&self.path, identity);
        }
    }
}

struct QuarantinedDestination {
    original: PathBuf,
    quarantine: PathBuf,
    // Keep the expected, public-name, and quarantine observations alive
    // through the namespace operation. They do not turn pathname unlink into
    // a portable conditional unlink, but they prevent cleanup from authorizing
    // removal after any identity mismatch we can observe.
    identities: Vec<same_file::Handle>,
}

impl QuarantinedDestination {
    fn expected_identity(&self) -> &same_file::Handle {
        self.identities
            .first()
            .expect("quarantine retains the staged identity")
    }

    fn retain_identity(&mut self, identity: same_file::Handle) {
        self.identities.push(identity);
    }

    fn restore(self) -> std::io::Result<()> {
        rename_noreplace(&self.quarantine, &self.original)
    }

    fn remove(self) -> std::io::Result<()> {
        // POSIX exposes no portable unlink-if-inode-matches primitive. The
        // final retained-handle check below is paired with this unguessable,
        // transaction-private sibling name; callers with directory-write
        // access must not mutate that private namespace.
        std::fs::remove_file(&self.quarantine)
    }

    fn preserve(self) {}
}

fn remove_file_if_owned(path: &Path, expected: same_file::Handle) -> std::io::Result<bool> {
    remove_file_if_owned_with(path, expected, || {}, || {})
}

// The first identity check avoids disturbing an obvious replacement but does
// not authorize deletion. Move the public name out of the way and recheck it:
// once the no-replace rename succeeds, a replacement installed at `path`
// cannot be touched by cleanup; only the transaction-unique quarantine name
// is eligible for removal.
fn remove_file_if_owned_with(
    path: &Path,
    expected: same_file::Handle,
    after_initial_identity_check: impl FnOnce(),
    before_final_namespace_operation: impl FnOnce(),
) -> std::io::Result<bool> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    if metadata.file_type().is_symlink() {
        return Ok(false);
    }
    let observed = same_file::Handle::from_path(path)?;
    if observed != expected {
        return Ok(false);
    }

    let quarantine = quarantine_path(path);
    after_initial_identity_check();
    match rename_noreplace(path, &quarantine) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    }
    let mut quarantined = QuarantinedDestination {
        original: path.to_path_buf(),
        quarantine,
        identities: vec![expected, observed],
    };
    if std::fs::symlink_metadata(&quarantined.quarantine)?
        .file_type()
        .is_symlink()
    {
        quarantined.restore()?;
        return Ok(false);
    }
    let current = same_file::Handle::from_path(&quarantined.quarantine)?;
    let owned_before_final_check = current == *quarantined.expected_identity();
    quarantined.retain_identity(current);
    if !owned_before_final_check {
        // This replacement came from the public name between the first check
        // and quarantine rename. Put it back without clobbering any newer
        // public replacement.
        quarantined.restore()?;
        return Ok(false);
    }

    before_final_namespace_operation();
    let metadata = match std::fs::symlink_metadata(&quarantined.quarantine) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            quarantined.preserve();
            return Ok(false);
        }
        Err(error) => return Err(error),
    };
    if metadata.file_type().is_symlink() {
        quarantined.preserve();
        return Ok(false);
    }
    let final_observed = same_file::Handle::from_path(&quarantined.quarantine)?;
    let owned_at_operation = final_observed == *quarantined.expected_identity();
    quarantined.retain_identity(final_observed);
    if !owned_at_operation {
        // A private-name replacement is unrelated. Leave it untouched at the
        // quarantine path and keep the requested destination available.
        quarantined.preserve();
        return Ok(false);
    }
    quarantined.remove()?;
    Ok(true)
}

fn quarantine_path(path: &Path) -> PathBuf {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    parent.join(format!(".pi-rollback-{}", uuid::Uuid::now_v7()))
}

fn rename_noreplace(source: &Path, destination: &Path) -> std::io::Result<()> {
    // `TempPath::persist_noclobber` uses renameat2/renameatx where available,
    // a create-only hard-link fallback elsewhere, and MoveFileExW *without*
    // MOVEFILE_REPLACE_EXISTING on Windows. On failure, reclaim the arbitrary
    // source path so TempPath's cleanup cannot remove the owned quarantine.
    let source = tempfile::TempPath::try_from_path(source.to_path_buf())?;
    match source.persist_noclobber(destination) {
        Ok(()) => Ok(()),
        Err(error) => {
            let persist_error = error.error;
            match error.path.keep() {
                Ok(_) => Err(persist_error),
                Err(mut keep_error) => {
                    let keep_message = keep_error.error.to_string();
                    keep_error.path.disable_cleanup(true);
                    Err(std::io::Error::new(
                        persist_error.kind(),
                        format!(
                            "{persist_error}; failed to preserve the no-replace source attributes: {keep_message}"
                        ),
                    ))
                }
            }
        }
    }
}

/// A validated v4 destination that is deleted unless explicitly committed.
///
/// The store can be cloned into generation preparation while this guard retains
/// publication ownership. Committing consumes the guard and leaves the
/// destination in place; every other exit removes the staged file.
#[derive(Debug)]
pub struct StagedSessionImport {
    store: SessionStore,
    destination: PathBuf,
    destination_identity: Option<same_file::Handle>,
}

impl StagedSessionImport {
    pub fn store(&self) -> &SessionStore {
        &self.store
    }

    pub fn path(&self) -> &Path {
        &self.destination
    }

    /// Revalidates the staged owner, shared writer, and current destination
    /// pathname as one filesystem object at the publication boundary.
    #[doc(hidden)]
    pub fn validate_publication(&self) -> Result<(), HistoryError> {
        let identity = self.destination_identity.as_ref().ok_or_else(|| {
            HistoryError::Storage("staged session import is no longer publication-owned".into())
        })?;
        self.store.validate_staged_identity(identity)
    }

    pub fn commit(mut self) {
        drop(self.destination_identity.take());
    }
}

impl Drop for StagedSessionImport {
    fn drop(&mut self) {
        if let Some(identity) = self.destination_identity.take() {
            self.store.close_writer_for_staged_rollback();
            let _ = remove_file_if_owned(&self.destination, identity);
        }
    }
}

/// Copies a native v4 source into a new validated destination.
///
/// The source remains read-only. The destination must not exist and is removed
/// when validation or staged ownership ends without a commit.
pub fn stage_session_import(
    source: &Path,
    destination: &Path,
) -> Result<StagedSessionImport, HistoryError> {
    stage_session_import_with(source, destination, || {})
}

fn stage_session_import_with(
    source: &Path,
    destination: &Path,
    after_bytes_written: impl FnOnce(),
) -> Result<StagedSessionImport, HistoryError> {
    if let Some(parent) = destination.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let (mut file, ownership) = OwnedDestination::create(destination)?;
    copy_v4(source, &mut file)?;
    after_bytes_written();
    let store = SessionStore::open_created_handle_preserving_bytes(
        destination,
        file,
        ownership.identity(),
    )?;
    Ok(StagedSessionImport {
        store,
        destination: destination.to_path_buf(),
        destination_identity: Some(ownership.disarm()),
    })
}

fn copy_v4(source: &Path, destination: &mut File) -> Result<(), HistoryError> {
    let mut source = File::open(source)?;
    std::io::copy(&mut source, &mut *destination)?;
    destination.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::fs;

    use crate::{SessionHeader, SessionStore};

    use super::*;

    fn create_source(path: &Path, cwd: &Path, id: &str) {
        let mut header = SessionHeader::new(id);
        header.set_wire_field_value("cwd", Some(&cwd)).unwrap();
        SessionStore::create(path, header).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn stage_rejects_path_replacement_before_store_construction() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("source.jsonl");
        let destination = directory.path().join("staged.jsonl");
        let replacement_source = directory.path().join("replacement.jsonl");
        create_source(&source, directory.path(), "source");
        create_source(&replacement_source, directory.path(), "replacement");
        let replacement = fs::read(&replacement_source).unwrap();

        let staged = stage_session_import_with(&source, &destination, || {
            fs::remove_file(&destination).unwrap();
            fs::write(&destination, &replacement).unwrap();
        });

        assert!(staged.is_err());
        drop(staged);
        assert_eq!(fs::read(&destination).unwrap(), replacement);
    }

    #[test]
    fn created_store_rejects_a_handle_from_different_staged_ownership() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("source.jsonl");
        let expected_path = directory.path().join("expected.jsonl");
        let actual_path = directory.path().join("actual.jsonl");
        create_source(&source, directory.path(), "source");
        let (expected_file, expected) = OwnedDestination::create(&expected_path).unwrap();
        drop(expected_file);
        let (mut actual_file, actual) = OwnedDestination::create(&actual_path).unwrap();
        copy_v4(&source, &mut actual_file).unwrap();

        let store = SessionStore::open_created_handle_preserving_bytes(
            &actual_path,
            actual_file,
            expected.identity(),
        );

        assert!(store.is_err());
        drop(actual);
        drop(expected);
        assert!(!actual_path.exists());
        assert!(!expected_path.exists());
    }

    #[cfg(unix)]
    #[test]
    fn identity_acquisition_failure_removes_only_the_owned_destination() {
        let directory = tempfile::tempdir().unwrap();
        let owned_destination = directory.path().join("owned-stage.jsonl");
        let error = OwnedDestination::create_with_identity(&owned_destination, |_| {
            Err(std::io::Error::other("injected identity failure"))
        })
        .unwrap_err();
        assert!(error.to_string().contains("injected identity failure"));
        assert!(!owned_destination.exists());

        let destination = directory.path().join("replaced-stage.jsonl");
        let replacement = b"external replacement\n";
        let error = OwnedDestination::create_with_identity(&destination, |identity_file| {
            drop(identity_file);
            fs::remove_file(&destination).unwrap();
            fs::write(&destination, replacement).unwrap();
            Err(std::io::Error::other("injected identity failure"))
        })
        .unwrap_err();

        assert!(error.to_string().contains("injected identity failure"));
        assert_eq!(fs::read(&destination).unwrap(), replacement);
    }

    #[cfg(unix)]
    #[test]
    fn cleanup_never_deletes_a_replacement_installed_after_identity_check() {
        let directory = tempfile::tempdir().unwrap();
        let destination = directory.path().join("stage.jsonl");
        let replacement = b"external replacement\n";
        let (file, ownership) = OwnedDestination::create(&destination).unwrap();
        drop(file);

        let removed = remove_file_if_owned_with(
            &destination,
            ownership.disarm(),
            || {
                fs::remove_file(&destination).unwrap();
                fs::write(&destination, replacement).unwrap();
            },
            || {},
        );

        assert!(!removed.unwrap());
        assert_eq!(fs::read(&destination).unwrap(), replacement);
    }

    #[cfg(unix)]
    #[test]
    fn cleanup_preserves_replacement_installed_at_final_quarantine_decision() {
        let directory = tempfile::tempdir().unwrap();
        let destination = directory.path().join("stage.jsonl");
        let replacement = b"unrelated quarantine replacement\n";
        let replacement_path = RefCell::new(None::<PathBuf>);
        let (file, ownership) = OwnedDestination::create(&destination).unwrap();
        drop(file);

        let removed = remove_file_if_owned_with(
            &destination,
            ownership.disarm(),
            || {},
            || {
                let quarantine = fs::read_dir(directory.path())
                    .unwrap()
                    .map(|entry| entry.unwrap().path())
                    .find(|path| {
                        path.file_name()
                            .is_some_and(|name| name.to_string_lossy().contains(".pi-rollback-"))
                    })
                    .unwrap();
                fs::remove_file(&quarantine).unwrap();
                fs::write(&quarantine, replacement).unwrap();
                *replacement_path.borrow_mut() = Some(quarantine);
            },
        );

        assert!(!removed.unwrap());
        assert!(!destination.exists());
        assert_eq!(
            fs::read(replacement_path.into_inner().unwrap()).unwrap(),
            replacement
        );
    }

    #[cfg(unix)]
    #[test]
    fn rollback_of_near_name_max_destination_is_clean_and_retryable() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("source.jsonl");
        let destination = directory.path().join("x".repeat(240));
        create_source(&source, directory.path(), "source");

        drop(stage_session_import(&source, &destination).unwrap());
        assert!(!destination.exists());
        drop(stage_session_import(&source, &destination).unwrap());
        assert!(!destination.exists());
    }

    #[test]
    fn rename_noreplace_keeps_an_existing_destination_unchanged() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("source.jsonl");
        let destination = directory.path().join("destination.jsonl");
        fs::write(&source, b"owned source\n").unwrap();
        fs::write(&destination, b"external destination\n").unwrap();

        assert!(rename_noreplace(&source, &destination).is_err());
        assert_eq!(fs::read(&source).unwrap(), b"owned source\n");
        assert_eq!(fs::read(&destination).unwrap(), b"external destination\n");
    }

    #[test]
    fn quarantine_restore_keeps_an_existing_destination_unchanged() {
        let directory = tempfile::tempdir().unwrap();
        let quarantine = directory.path().join(".pi-rollback-owned.jsonl");
        let destination = directory.path().join("destination.jsonl");
        fs::write(&quarantine, b"owned quarantine\n").unwrap();
        fs::write(&destination, b"external destination\n").unwrap();

        let error = QuarantinedDestination {
            original: destination.clone(),
            quarantine: quarantine.clone(),
            identities: vec![same_file::Handle::from_path(&quarantine).unwrap()],
        }
        .restore()
        .unwrap_err();

        assert!(matches!(
            error.kind(),
            std::io::ErrorKind::AlreadyExists | std::io::ErrorKind::PermissionDenied
        ));
        assert_eq!(fs::read(&quarantine).unwrap(), b"owned quarantine\n");
        assert_eq!(fs::read(&destination).unwrap(), b"external destination\n");
    }
}
