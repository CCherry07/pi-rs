use std::fs::{File, OpenOptions};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use fs2::FileExt;

use crate::DaemonError;

/// Exclusive OS-locked private daemon directory (`<agent_dir>/daemon/`, mode `0700`).
///
/// Enforces single-owner OS user isolation:
/// - Rejects filesystem root (`/`), user `$HOME`, symlinks, and group/world-writable
///   parent (`agent_dir`) or target (`<agent_dir>/daemon`) directories.
/// - Sets directory permissions to `0700` and state file permissions to `0600` on Unix.
/// - Holds a non-blocking exclusive OS file lock on `<agent_dir>/daemon/daemon.lock`
///   for the lifetime of this guard.
#[derive(Debug)]
pub struct PrivateDaemonDir {
    agent_dir: PathBuf,
    daemon_dir: PathBuf,
    lock_file: File,
}

impl PrivateDaemonDir {
    pub fn open(agent_dir: &Path) -> Result<Self, DaemonError> {
        if agent_dir.as_os_str().is_empty() {
            return Err(DaemonError::InsecurePath(
                "agent directory path must not be empty".to_owned(),
            ));
        }

        let resolved_agent_dir = pi_utils::path::absolute_from_current_dir(agent_dir);
        reject_root_or_home(&resolved_agent_dir)?;
        prepare_agent_parent_dir(&resolved_agent_dir)?;
        reject_root_or_home(&resolved_agent_dir)?;

        let daemon_dir = resolved_agent_dir.join("daemon");
        reject_root_or_home(&daemon_dir)?;
        prepare_private_daemon_dir(&daemon_dir)?;

        let lock_path = daemon_dir.join("daemon.lock");
        let lock_file = open_or_create_private_file(&lock_path)?;
        match lock_file.try_lock_exclusive() {
            Ok(()) => {}
            Err(error) if is_lock_contention(&error) => {
                return Err(DaemonError::AlreadyRunning { lock_path });
            }
            Err(error) => return Err(DaemonError::Io(error)),
        }

        Ok(Self {
            agent_dir: resolved_agent_dir,
            daemon_dir,
            lock_file,
        })
    }

    pub fn agent_dir(&self) -> &Path {
        &self.agent_dir
    }

    pub fn path(&self) -> &Path {
        &self.daemon_dir
    }

    pub fn state_db_path(&self) -> PathBuf {
        self.daemon_dir.join("state.db")
    }

    pub fn lock_path(&self) -> PathBuf {
        self.daemon_dir.join("daemon.lock")
    }

    pub fn socket_path(&self) -> PathBuf {
        self.daemon_dir.join("daemon.sock")
    }

    pub fn worktrees_dir(&self) -> PathBuf {
        self.daemon_dir.join("worktrees")
    }

    /// Creates or opens a regular file inside the daemon directory, rejecting symlinks
    /// and group/world-writable pre-existing files and enforcing `0600` on Unix.
    pub fn ensure_private_file(&self, path: &Path) -> Result<File, DaemonError> {
        if !path.starts_with(&self.daemon_dir) {
            return Err(DaemonError::InsecurePath(format!(
                "daemon file {} must reside inside {}",
                path.display(),
                self.daemon_dir.display()
            )));
        }
        open_or_create_private_file(path)
    }

    /// Verifies an optional companion file (such as `state.db-wal` or `state.db-shm`)
    /// is not a symlink and enforces `0600` permissions on Unix when present.
    pub fn enforce_companion_file_permissions(
        &self,
        path: &Path,
        reject_group_world_writable: bool,
    ) -> Result<(), DaemonError> {
        if !path.starts_with(&self.daemon_dir) {
            return Err(DaemonError::InsecurePath(format!(
                "companion file {} must reside inside {}",
                path.display(),
                self.daemon_dir.display()
            )));
        }
        let metadata = match std::fs::symlink_metadata(path) {
            Ok(meta) => meta,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(DaemonError::Io(error)),
        };
        if metadata.file_type().is_symlink() {
            return Err(DaemonError::InsecurePath(format!(
                "daemon state file {} must not be a symlink",
                path.display()
            )));
        }
        if !metadata.is_file() {
            return Err(DaemonError::InsecurePath(format!(
                "daemon state path {} is not a regular file",
                path.display()
            )));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = metadata.permissions().mode() & 0o777;
            if reject_group_world_writable && (mode & 0o022) != 0 {
                return Err(DaemonError::InsecurePath(format!(
                    "daemon state file {} has group/world-writable permissions ({mode:04o})",
                    path.display()
                )));
            }
            if mode != 0o600 {
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
            }
        }
        #[cfg(not(unix))]
        let _ = reject_group_world_writable;
        Ok(())
    }
}

impl Drop for PrivateDaemonDir {
    fn drop(&mut self) {
        let _ = self.lock_file.unlock();
    }
}

fn is_lock_contention(error: &std::io::Error) -> bool {
    error.kind() == ErrorKind::WouldBlock
        || error.raw_os_error() == fs2::lock_contended_error().raw_os_error()
}

fn user_home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("USERPROFILE")
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        })
}

fn reject_root_or_home(path: &Path) -> Result<(), DaemonError> {
    if path.parent().is_none() {
        return Err(DaemonError::InsecurePath(format!(
            "daemon directory cannot be rooted directly at filesystem root {}",
            path.display()
        )));
    }
    if let Ok(canonical) = std::fs::canonicalize(path)
        && canonical.parent().is_none()
    {
        return Err(DaemonError::InsecurePath(format!(
            "daemon directory {} resolves to filesystem root",
            path.display()
        )));
    }

    if let Some(home) = user_home_dir() {
        let resolved_home = pi_utils::path::absolute_from_current_dir(&home);
        if path == resolved_home {
            return Err(DaemonError::InsecurePath(format!(
                "agent directory {} must be a dedicated subdirectory, not $HOME",
                path.display()
            )));
        }
        if let (Ok(canonical_path), Ok(canonical_home)) = (
            std::fs::canonicalize(path),
            std::fs::canonicalize(&resolved_home),
        ) && canonical_path == canonical_home
        {
            return Err(DaemonError::InsecurePath(format!(
                "agent directory {} resolves to $HOME ({})",
                path.display(),
                canonical_home.display()
            )));
        }
    }
    Ok(())
}

fn prepare_agent_parent_dir(agent_dir: &Path) -> Result<(), DaemonError> {
    match std::fs::symlink_metadata(agent_dir) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() {
                return Err(DaemonError::InsecurePath(format!(
                    "agent directory {} must not be a symlink",
                    agent_dir.display()
                )));
            }
            if !metadata.is_dir() {
                return Err(DaemonError::InsecurePath(format!(
                    "agent path {} is not a directory",
                    agent_dir.display()
                )));
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = metadata.permissions().mode() & 0o7777;
                if (mode & 0o022) != 0 {
                    return Err(DaemonError::InsecurePath(format!(
                        "agent directory {} has group/world-writable permissions ({:04o})",
                        agent_dir.display(),
                        mode & 0o777
                    )));
                }
            }
            Ok(())
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {
            validate_nearest_existing_ancestor(agent_dir)?;
            create_dir_0700_recursive(agent_dir)
        }
        Err(error) => Err(DaemonError::Io(error)),
    }
}

fn validate_nearest_existing_ancestor(target: &Path) -> Result<(), DaemonError> {
    for ancestor in target.ancestors().skip(1) {
        match std::fs::metadata(ancestor) {
            Ok(metadata) => {
                if !metadata.is_dir() {
                    return Err(DaemonError::InsecurePath(format!(
                        "ancestor path {} is not a directory",
                        ancestor.display()
                    )));
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let mode = metadata.permissions().mode() & 0o7777;
                    let writable_by_others = (mode & 0o022) != 0;
                    let sticky = (mode & 0o1000) != 0;
                    if writable_by_others && !sticky {
                        return Err(DaemonError::InsecurePath(format!(
                            "parent directory {} has group/world-writable permissions without sticky bit ({:04o})",
                            ancestor.display(),
                            mode & 0o777
                        )));
                    }
                }
                return Ok(());
            }
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Err(error) => return Err(DaemonError::Io(error)),
        }
    }
    Ok(())
}

fn prepare_private_daemon_dir(daemon_dir: &Path) -> Result<(), DaemonError> {
    match std::fs::symlink_metadata(daemon_dir) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() {
                return Err(DaemonError::InsecurePath(format!(
                    "daemon directory {} must not be a symlink",
                    daemon_dir.display()
                )));
            }
            if !metadata.is_dir() {
                return Err(DaemonError::InsecurePath(format!(
                    "daemon path {} is not a directory",
                    daemon_dir.display()
                )));
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = metadata.permissions().mode() & 0o777;
                if (mode & 0o022) != 0 {
                    return Err(DaemonError::InsecurePath(format!(
                        "daemon directory {} has group/world-writable permissions ({mode:04o})",
                        daemon_dir.display()
                    )));
                }
                if mode != 0o700 {
                    std::fs::set_permissions(daemon_dir, std::fs::Permissions::from_mode(0o700))?;
                }
            }
            Ok(())
        }
        Err(error) if error.kind() == ErrorKind::NotFound => create_dir_0700_single(daemon_dir),
        Err(error) => Err(DaemonError::Io(error)),
    }
}

fn create_dir_0700_recursive(path: &Path) -> Result<(), DaemonError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true).mode(0o700);
        builder.create(path)?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(path)?;
    }
    Ok(())
}

fn create_dir_0700_single(path: &Path) -> Result<(), DaemonError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        let mut builder = std::fs::DirBuilder::new();
        builder.mode(0o700);
        builder.create(path)?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir(path)?;
    }
    Ok(())
}

fn open_or_create_private_file(path: &Path) -> Result<File, DaemonError> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() {
                return Err(DaemonError::InsecurePath(format!(
                    "daemon state file {} must not be a symlink",
                    path.display()
                )));
            }
            if !metadata.is_file() {
                return Err(DaemonError::InsecurePath(format!(
                    "daemon state path {} is not a regular file",
                    path.display()
                )));
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = metadata.permissions().mode() & 0o777;
                if (mode & 0o022) != 0 {
                    return Err(DaemonError::InsecurePath(format!(
                        "daemon state file {} has group/world-writable permissions ({mode:04o})",
                        path.display()
                    )));
                }
            }
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(DaemonError::Io(error)),
    }

    let mut options = OpenOptions::new();
    options.create(true).read(true).write(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = file.metadata()?.permissions().mode() & 0o777;
        if mode != 0o600 {
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
    }
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DaemonStore, SCHEMA_VERSION};

    #[test]
    fn private_dir_rejects_symlink_and_group_writable_permissions_and_reclaims_lock_after_drop() {
        assert!(matches!(
            PrivateDaemonDir::open(Path::new("/")),
            Err(DaemonError::InsecurePath(_))
        ));
        if let Some(home) = std::env::var_os("HOME") {
            assert!(matches!(
                PrivateDaemonDir::open(Path::new(&home)),
                Err(DaemonError::InsecurePath(_))
            ));
        }

        let sandbox = tempfile::tempdir().expect("create tempdir");

        #[cfg(unix)]
        {
            use std::os::unix::fs::{PermissionsExt, symlink};

            let real_target = sandbox.path().join("real-target");
            std::fs::create_dir_all(&real_target).expect("create real target");
            std::fs::set_permissions(&real_target, std::fs::Permissions::from_mode(0o700))
                .expect("chmod 0700");

            let symlink_agent = sandbox.path().join("symlink-agent");
            symlink(&real_target, &symlink_agent).expect("symlink agent dir");
            assert!(
                matches!(
                    PrivateDaemonDir::open(&symlink_agent),
                    Err(DaemonError::InsecurePath(_))
                ),
                "symlink agent_dir must be rejected"
            );

            let agent_with_symlink_daemon = sandbox.path().join("agent-symlink-daemon");
            std::fs::create_dir_all(&agent_with_symlink_daemon).expect("create agent dir");
            std::fs::set_permissions(
                &agent_with_symlink_daemon,
                std::fs::Permissions::from_mode(0o700),
            )
            .expect("chmod 0700");
            symlink(&real_target, agent_with_symlink_daemon.join("daemon"))
                .expect("symlink daemon dir");
            assert!(
                matches!(
                    PrivateDaemonDir::open(&agent_with_symlink_daemon),
                    Err(DaemonError::InsecurePath(_))
                ),
                "symlink <agent_dir>/daemon must be rejected"
            );

            let world_writable_agent = sandbox.path().join("world-writable-agent");
            std::fs::create_dir_all(&world_writable_agent).expect("create 0777 agent dir");
            std::fs::set_permissions(
                &world_writable_agent,
                std::fs::Permissions::from_mode(0o777),
            )
            .expect("chmod 0777");
            assert!(
                matches!(
                    PrivateDaemonDir::open(&world_writable_agent),
                    Err(DaemonError::InsecurePath(_))
                ),
                "0777 parent agent_dir must be rejected"
            );

            let group_writable_daemon_agent = sandbox.path().join("group-writable-daemon");
            let precreated_daemon = group_writable_daemon_agent.join("daemon");
            std::fs::create_dir_all(&precreated_daemon).expect("create daemon dir");
            std::fs::set_permissions(
                &group_writable_daemon_agent,
                std::fs::Permissions::from_mode(0o700),
            )
            .expect("chmod agent 0700");
            std::fs::set_permissions(&precreated_daemon, std::fs::Permissions::from_mode(0o770))
                .expect("chmod daemon 0770");
            assert!(
                matches!(
                    PrivateDaemonDir::open(&group_writable_daemon_agent),
                    Err(DaemonError::InsecurePath(_))
                ),
                "group-writable 0770 <agent_dir>/daemon must be rejected"
            );

            let symlink_lock_agent = sandbox.path().join("symlink-lock-agent");
            let symlink_lock_daemon = symlink_lock_agent.join("daemon");
            std::fs::create_dir_all(&symlink_lock_daemon).expect("create daemon dir");
            std::fs::set_permissions(&symlink_lock_agent, std::fs::Permissions::from_mode(0o700))
                .expect("chmod 0700");
            std::fs::set_permissions(&symlink_lock_daemon, std::fs::Permissions::from_mode(0o700))
                .expect("chmod 0700");
            let dummy_file = sandbox.path().join("dummy-lock-target");
            std::fs::write(&dummy_file, b"").expect("create dummy target");
            symlink(&dummy_file, symlink_lock_daemon.join("daemon.lock"))
                .expect("symlink daemon.lock");
            assert!(
                matches!(
                    PrivateDaemonDir::open(&symlink_lock_agent),
                    Err(DaemonError::InsecurePath(_))
                ),
                "symlink daemon.lock must be rejected"
            );
        }

        let valid_agent = sandbox.path().join("valid-agent");
        let first_dir =
            PrivateDaemonDir::open(&valid_agent).expect("open valid private daemon dir");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let dir_mode = std::fs::symlink_metadata(first_dir.path())
                .expect("stat daemon dir")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(dir_mode, 0o700, "daemon dir must enforce 0700");

            let lock_mode = std::fs::symlink_metadata(first_dir.lock_path())
                .expect("stat daemon.lock")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(lock_mode, 0o600, "daemon.lock must enforce 0600");
        }

        let second_attempt = PrivateDaemonDir::open(&valid_agent);
        assert!(
            matches!(second_attempt, Err(DaemonError::AlreadyRunning { .. })),
            "second live open must fail with AlreadyRunning, got: {second_attempt:?}"
        );

        let store = DaemonStore::open(&first_dir).expect("open SQLite WAL state.db");
        assert_eq!(
            store.schema_version().expect("read schema version"),
            SCHEMA_VERSION
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let db_mode = std::fs::symlink_metadata(first_dir.state_db_path())
                .expect("stat state.db")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(db_mode, 0o600, "state.db must enforce 0600");
        }
        drop(store);
        drop(first_dir);

        let reclaimed_dir =
            PrivateDaemonDir::open(&valid_agent).expect("reclaim daemon.lock after first drop");
        drop(reclaimed_dir);

        let corrupt_agent = sandbox.path().join("corrupt-agent");
        let corrupt_dir = PrivateDaemonDir::open(&corrupt_agent).expect("open corrupt agent dir");
        std::fs::write(
            corrupt_dir.state_db_path(),
            b"not-a-valid-sqlite-header-at-all",
        )
        .expect("write corrupt state.db bytes");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(
                corrupt_dir.state_db_path(),
                std::fs::Permissions::from_mode(0o600),
            )
            .expect("chmod 0600 corrupt state.db");
        }
        let corrupt_err =
            DaemonStore::open(&corrupt_dir).expect_err("corrupt state.db must fail to open");
        assert!(
            corrupt_err.is_fatal_storage(),
            "corrupt state.db must classify as FatalStorage, got: {corrupt_err:?}"
        );
    }
}
