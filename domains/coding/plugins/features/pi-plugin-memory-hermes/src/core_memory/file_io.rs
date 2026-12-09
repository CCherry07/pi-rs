//! Atomic file publishing, exclusive locks, conflict detection, drift backup
//! guards (#26045), recovery-artifact pruning, and legacy directory migration.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use pi_utils::time::unix_timestamp_ms as now_ms;
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;

use super::entries::{MemoryResult, decode_entry, failure_result, parse_entries};
use crate::config::{ENTRY_DELIMITER, MEMORY_FILE, char_len};
use crate::model::{MemoryTarget, StoreError};

pub(crate) const MAX_EXTERNAL_WRITE_RETRIES: usize = 2;
const RECOVERY_ACTIVE_GRACE_MS: i64 = 7 * 24 * 60 * 60 * 1_000;
const RECOVERY_MAX_COUNT: usize = 32;
const RECOVERY_MAX_BYTES: u64 = 64 * 1024 * 1024;
const RETIRED_RECOVERY_MAX_AGE_MS: i64 = 30 * 24 * 60 * 60 * 1_000;
const RETIRED_RECOVERY_MAX_COUNT: usize = 32;
const RETIRED_RECOVERY_MAX_BYTES: u64 = 64 * 1024 * 1024;
const CONFLICT_ACTIVE_GRACE_MS: i64 = 7 * 24 * 60 * 60 * 1_000;
const CONFLICT_MAX_AGE_MS: i64 = 30 * 24 * 60 * 60 * 1_000;
const CONFLICT_MAX_COUNT: usize = 32;
const CONFLICT_MAX_BYTES: u64 = 64 * 1024 * 1024;

pub(crate) struct MemoryFileSnapshot {
    pub(crate) raw: String,
    pub(crate) bytes: Vec<u8>,
    pub(crate) fingerprint: String,
}

#[derive(Debug)]
pub(crate) enum PublishError {
    Conflict,
    Io(std::io::Error),
}

impl From<std::io::Error> for PublishError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

pub(crate) fn absolutize(base: &Path, path: PathBuf) -> PathBuf {
    if path.is_absolute() {
        path
    } else {
        base.join(path)
    }
}

pub(crate) fn hash_bytes(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

pub(crate) fn fingerprint(path: &Path) -> Result<String, std::io::Error> {
    match fs::read(path) {
        Ok(raw) => Ok(hash_bytes(&raw)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok("missing".to_string()),
        Err(error) => Err(error),
    }
}

pub(crate) fn read_entries(path: &Path) -> Result<Vec<String>, std::io::Error> {
    let mut raw = String::new();
    match File::open(path) {
        Ok(mut file) => file.read_to_string(&mut raw)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    Ok(parse_entries(&raw))
}

pub(crate) fn read_memory_snapshot(path: &Path) -> Result<MemoryFileSnapshot, std::io::Error> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(MemoryFileSnapshot {
                raw: String::new(),
                bytes: Vec::new(),
                fingerprint: "missing".to_string(),
            });
        }
        Err(error) => return Err(error),
    };
    let fingerprint = hash_bytes(&bytes);
    let raw = std::str::from_utf8(&bytes)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    let raw = raw.strip_prefix('\u{feff}').unwrap_or(raw).to_string();
    Ok(MemoryFileSnapshot {
        raw,
        bytes,
        fingerprint,
    })
}

pub(crate) fn unreadable_file_result(path: &Path, error: &std::io::Error) -> MemoryResult {
    failure_result(format!(
        "Refusing to write {} because the existing memory file could not be read without data loss ({error}). The file was left unchanged.",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("memory file")
    ))
}

pub(crate) fn external_drift_result(
    target: MemoryTarget,
    path: &Path,
    snapshot: &MemoryFileSnapshot,
    limit: usize,
) -> Option<MemoryResult> {
    if snapshot.raw.trim().is_empty() {
        return None;
    }
    let entries = parse_entries(&snapshot.raw);
    let roundtrip = entries.join(ENTRY_DELIMITER);
    let oversized_entry = entries
        .iter()
        .map(|entry| char_len(&decode_entry(entry).text))
        .max()
        .unwrap_or(0)
        > limit;
    if snapshot.raw.trim() == roundtrip && !oversized_entry {
        return None;
    }

    let backup = write_drift_backup(path, &snapshot.bytes);
    let backup_display = backup.unwrap_or_else(|error| {
        format!(
            "{} (BACKUP FAILED — file unchanged on disk: {error})",
            drift_backup_path(path).display()
        )
    });
    Some(MemoryResult {
        success: false,
        target: Some(target),
        error: Some(format!(
            "Refusing to write {}: file on disk has content that wouldn't round-trip through the memory tool (likely added by the patch tool, a shell append, a manual edit, or a concurrent session). A snapshot was saved to {backup_display}. Resolve the drift first — either rewrite the file as a clean §-delimited list of entries, or move the extra content out — then retry. This guard exists to prevent silent data loss (issue #26045).",
            path.file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("memory file")
        )),
        drift_backup: Some(backup_display),
        remediation: Some(
            "Open the .bak file, integrate the missing entries into the memory tool one at a time with memory(action=add, content=...), then remove or rewrite the original file to a clean state."
                .to_string(),
        ),
        ..MemoryResult::default()
    })
}

fn drift_backup_path(path: &Path) -> PathBuf {
    PathBuf::from(format!("{}.bak.{}", path.display(), now_ms()))
}

fn write_drift_backup(path: &Path, bytes: &[u8]) -> Result<String, std::io::Error> {
    let base = drift_backup_path(path);
    for sequence in 0..=100_u8 {
        let backup = if sequence == 0 {
            base.clone()
        } else {
            PathBuf::from(format!("{}.{}", base.display(), sequence))
        };
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&backup)
        {
            Ok(mut file) => {
                file.write_all(bytes)?;
                file.sync_all()?;
                return Ok(backup.display().to_string());
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "could not allocate a unique drift-backup path",
    ))
}

pub(crate) fn write_entries(
    path: &Path,
    entries: &[String],
    expected_before: &str,
) -> Result<String, PublishError> {
    let parent = path.parent().expect("memory path has parent");
    fs::create_dir_all(parent)?;
    let mut temporary = NamedTempFile::new_in(parent)?;
    let content = entries.join(ENTRY_DELIMITER);
    temporary.write_all(content.as_bytes())?;
    temporary.as_file_mut().sync_all()?;
    if fingerprint(path)? != expected_before {
        return Err(PublishError::Conflict);
    }
    prune_recovery_files(
        path,
        fs::metadata(path).map_or(0, |metadata| metadata.len()),
    );

    if expected_before == "missing" {
        match fs::hard_link(temporary.path(), path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                return Err(PublishError::Conflict);
            }
            Err(error) => return Err(error.into()),
        }
    } else {
        let recovery = recovery_path(path, "recovery");
        match fs::rename(path, &recovery) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(PublishError::Conflict);
            }
            Err(error) => return Err(error.into()),
        }
        if fingerprint(&recovery)? != expected_before {
            restore_displaced(&recovery, path)?;
            return Err(PublishError::Conflict);
        }
        match fs::hard_link(temporary.path(), path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                restore_displaced(&recovery, path)?;
                return Err(PublishError::Conflict);
            }
            Err(error) => {
                restore_displaced(&recovery, path)?;
                return Err(error.into());
            }
        }
        if fingerprint(&recovery)? != expected_before {
            rollback_published(temporary.path(), &recovery, path)?;
            return Err(PublishError::Conflict);
        }
    }

    let expected_after = hash_bytes(content.as_bytes());
    let published = fingerprint(path)?;
    if published != expected_after {
        return Err(PublishError::Conflict);
    }
    prune_recovery_files(path, 0);
    Ok(published)
}

fn restore_displaced(recovery: &Path, path: &Path) -> Result<(), std::io::Error> {
    if path.exists() {
        return Ok(());
    }
    match fs::hard_link(recovery, path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(error),
    }
}

fn rollback_published(
    temporary: &Path,
    recovery: &Path,
    path: &Path,
) -> Result<(), std::io::Error> {
    if path.exists() && same_file::is_same_file(temporary, path).unwrap_or(false) {
        let conflict = recovery_path(path, "conflict-local");
        fs::rename(path, conflict)?;
    }
    restore_displaced(recovery, path)
}

fn recovery_path(path: &Path, kind: &str) -> PathBuf {
    path.with_file_name(format!(
        ".{}.{}-{}-{}",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("memory"),
        kind,
        now_ms(),
        uuid::Uuid::new_v4()
    ))
}

struct RecoveryCandidate {
    path: PathBuf,
    metadata: fs::Metadata,
}

pub(crate) fn prune_recovery_files(path: &Path, upcoming_bytes: u64) {
    let Some(parent) = path.parent() else {
        return;
    };
    let Some(file_name) = path.file_name().and_then(|name| name.to_str()) else {
        return;
    };
    let names = match fs::read_dir(parent) {
        Ok(entries) => entries.filter_map(Result::ok).collect::<Vec<_>>(),
        Err(_) => return,
    };

    let mut recovery = recovery_candidates(&names, file_name, "recovery");
    recovery.sort_by(|left, right| {
        right
            .metadata
            .modified()
            .ok()
            .cmp(&left.metadata.modified().ok())
    });
    let active_cutoff = now_ms().saturating_sub(RECOVERY_ACTIVE_GRACE_MS);
    let mut retained_count = 0_usize;
    let mut retained_bytes = 0_u64;
    let byte_limit = RECOVERY_MAX_BYTES.saturating_sub(upcoming_bytes);
    for candidate in recovery {
        let modified_ms = candidate
            .metadata
            .modified()
            .ok()
            .and_then(|value| value.duration_since(std::time::UNIX_EPOCH).ok())
            .and_then(|value| i64::try_from(value.as_millis()).ok())
            .unwrap_or(0);
        let within_grace = modified_ms >= active_cutoff;
        let within_count = retained_count < RECOVERY_MAX_COUNT.saturating_sub(1);
        let within_bytes = retained_bytes.saturating_add(candidate.metadata.len()) <= byte_limit;
        if (within_grace || retained_count == 0) && within_count && within_bytes {
            retained_count = retained_count.saturating_add(1);
            retained_bytes = retained_bytes.saturating_add(candidate.metadata.len());
        } else {
            let _ = retire_recovery_file(&candidate.path, path);
        }
    }

    let entries = match fs::read_dir(parent) {
        Ok(entries) => entries.filter_map(Result::ok).collect::<Vec<_>>(),
        Err(_) => return,
    };
    prune_artifact_tier(
        recovery_candidates(&entries, file_name, "retired"),
        now_ms().saturating_sub(RETIRED_RECOVERY_MAX_AGE_MS),
        RETIRED_RECOVERY_MAX_COUNT,
        RETIRED_RECOVERY_MAX_BYTES,
    );

    let grace_cutoff = now_ms().saturating_sub(CONFLICT_ACTIVE_GRACE_MS);
    let max_age_cutoff = now_ms().saturating_sub(CONFLICT_MAX_AGE_MS);
    let mut conflicts = recovery_candidates(&entries, file_name, "conflict-local");
    conflicts.sort_by(|left, right| {
        right
            .metadata
            .modified()
            .ok()
            .cmp(&left.metadata.modified().ok())
    });
    let mut count = 0_usize;
    let mut bytes = 0_u64;
    for candidate in conflicts {
        let modified_ms = modified_ms(&candidate.metadata);
        let within_grace = modified_ms >= grace_cutoff;
        let within_age = modified_ms >= max_age_cutoff;
        let within_count = count < CONFLICT_MAX_COUNT;
        let within_bytes = bytes.saturating_add(candidate.metadata.len()) <= CONFLICT_MAX_BYTES;
        if (within_grace || within_age) && within_count && within_bytes {
            count = count.saturating_add(1);
            bytes = bytes.saturating_add(candidate.metadata.len());
        } else {
            let _ = fs::remove_file(candidate.path);
        }
    }
}

fn recovery_candidates(
    entries: &[fs::DirEntry],
    file_name: &str,
    kind: &str,
) -> Vec<RecoveryCandidate> {
    entries
        .iter()
        .filter_map(|entry| {
            let name = entry.file_name();
            let name = name.to_str()?;
            is_recovery_artifact_name(name, file_name, kind)?;
            let metadata = fs::symlink_metadata(entry.path()).ok()?;
            (!metadata.file_type().is_symlink() && metadata.is_file()).then_some(
                RecoveryCandidate {
                    path: entry.path(),
                    metadata,
                },
            )
        })
        .collect()
}

fn is_recovery_artifact_name(name: &str, file_name: &str, kind: &str) -> Option<()> {
    let tail = name.strip_prefix(&format!(".{file_name}.{kind}-"))?;
    let (timestamp, uuid) = tail.split_once('-')?;
    if timestamp.is_empty() || !timestamp.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let uuid = uuid::Uuid::parse_str(uuid).ok()?;
    if !(1..=5).contains(&uuid.get_version_num()) || uuid.get_variant() != uuid::Variant::RFC4122 {
        return None;
    }
    Some(())
}

fn modified_ms(metadata: &fs::Metadata) -> i64 {
    metadata
        .modified()
        .ok()
        .and_then(|value| value.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|value| i64::try_from(value.as_millis()).ok())
        .unwrap_or(0)
}

fn prune_artifact_tier(
    mut candidates: Vec<RecoveryCandidate>,
    cutoff_ms: i64,
    max_count: usize,
    max_bytes: u64,
) {
    candidates.sort_by(|left, right| {
        right
            .metadata
            .modified()
            .ok()
            .cmp(&left.metadata.modified().ok())
    });
    let mut count = 0_usize;
    let mut bytes = 0_u64;
    for candidate in candidates {
        let within_age = modified_ms(&candidate.metadata) >= cutoff_ms;
        let within_count = count < max_count;
        let within_bytes = bytes.saturating_add(candidate.metadata.len()) <= max_bytes;
        if within_age && within_count && within_bytes {
            count = count.saturating_add(1);
            bytes = bytes.saturating_add(candidate.metadata.len());
        } else {
            let _ = fs::remove_file(candidate.path);
        }
    }
}

fn retire_recovery_file(recovery: &Path, file_path: &Path) -> Result<(), std::io::Error> {
    let retired = recovery_path(file_path, "retired");
    let temporary = PathBuf::from(format!("{}.tmp", retired.display()));
    let snapshot = fs::read(recovery)?;
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut handle = options.open(&temporary)?;
    let result = (|| {
        handle.write_all(&snapshot)?;
        handle.sync_all()?;
        drop(handle);
        fs::rename(&temporary, &retired)?;
        fs::remove_file(recovery)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

pub(crate) fn scan_project_root(
    root: &Path,
    excluded: &HashSet<String>,
    projects: &mut HashMap<String, PathBuf>,
) -> Result<(), StoreError> {
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    for entry in entries {
        let entry = entry?;
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if name.starts_with('.') || excluded.contains(&name) || projects.contains_key(&name) {
            continue;
        }
        let Some(memory_file) = authoritative_project_memory_file(root, &name)? else {
            continue;
        };
        if memory_file.exists() {
            projects.insert(name, memory_file);
        }
    }
    Ok(())
}

fn authoritative_project_memory_file(
    root: &Path,
    project_name: &str,
) -> Result<Option<PathBuf>, StoreError> {
    if !safe_project_name(root, project_name) {
        return Ok(None);
    }
    let canonical_root = match fs::canonicalize(root) {
        Ok(path) => path,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Some(root.join(project_name).join(MEMORY_FILE)));
        }
        Err(error) => return Err(error.into()),
    };
    let project_dir = root.join(project_name);
    let metadata = match fs::symlink_metadata(&project_dir) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Some(canonical_root.join(project_name).join(MEMORY_FILE)));
        }
        Err(error) => return Err(error.into()),
    };
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Ok(None);
    }
    let canonical_project = fs::canonicalize(&project_dir)?;
    if canonical_project.parent() != Some(canonical_root.as_path()) {
        return Ok(None);
    }

    let memory_file = project_dir.join(MEMORY_FILE);
    let metadata = match fs::symlink_metadata(&memory_file) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Some(canonical_project.join(MEMORY_FILE)));
        }
        Err(error) => return Err(error.into()),
    };
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Ok(None);
    }
    let canonical_memory = fs::canonicalize(memory_file)?;
    if canonical_memory.parent() != Some(canonical_project.as_path())
        || canonical_memory.file_name().and_then(|name| name.to_str()) != Some(MEMORY_FILE)
    {
        return Ok(None);
    }
    Ok(Some(canonical_memory))
}

fn safe_project_name(root: &Path, name: &str) -> bool {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || Path::new(name).is_absolute()
    {
        return false;
    }
    let project = root.join(name);
    project.parent() == Some(root)
        && project.file_name().and_then(|value| value.to_str()) == Some(name)
}

pub(crate) fn migrate_extension_root(
    agent_dir: &Path,
    target: &Path,
) -> Result<(), std::io::Error> {
    let legacy = agent_dir.join("memory");
    if !legacy.is_dir() || legacy == target {
        return Ok(());
    }
    fs::create_dir_all(target)?;
    migrate_legacy_database(&legacy, target)?;
    move_directory_contents(&legacy, target, true)?;
    if fs::read_dir(&legacy)?.next().is_none() {
        let _ = fs::remove_dir(&legacy);
    }
    Ok(())
}

fn migrate_legacy_database(source_root: &Path, target_root: &Path) -> Result<(), std::io::Error> {
    let source = source_root.join("sessions.db");
    let target = target_root.join("sessions.db");
    if !source.is_file() || target.exists() {
        return Ok(());
    }
    let staged = target_root.join(format!(".sessions.db.migration-{}", uuid::Uuid::new_v4()));
    let backup_result = (|| -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let source_connection = rusqlite::Connection::open_with_flags(
            &source,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?;
        let mut target_connection = rusqlite::Connection::open(&staged)?;
        {
            let backup = rusqlite::backup::Backup::new(&source_connection, &mut target_connection)?;
            backup.run_to_completion(64, std::time::Duration::from_millis(10), None)?;
        }
        let integrity: String =
            target_connection.query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
        if integrity != "ok" {
            return Err(
                format!("staged SQLite snapshot failed integrity_check: {integrity}").into(),
            );
        }
        drop(target_connection);
        drop(source_connection);
        fs::rename(&staged, &target)?;
        Ok(())
    })();
    if let Err(error) = backup_result {
        let _ = fs::remove_file(&staged);
        return Err(std::io::Error::other(error.to_string()));
    }
    for suffix in ["", "-wal", "-shm"] {
        let path = PathBuf::from(format!("{}{suffix}", source.display()));
        if path.exists() {
            fs::remove_file(path)?;
        }
    }
    Ok(())
}

fn move_directory_contents(
    source: &Path,
    destination: &Path,
    skip_database: bool,
) -> Result<(), std::io::Error> {
    fs::create_dir_all(destination)?;
    let entries = fs::read_dir(source)?.collect::<Result<Vec<_>, _>>()?;
    for entry in entries {
        let name = entry.file_name();
        let name_text = name.to_string_lossy();
        if skip_database
            && matches!(
                name_text.as_ref(),
                "sessions.db" | "sessions.db-wal" | "sessions.db-shm"
            )
        {
            continue;
        }
        let source_path = entry.path();
        let target_path = destination.join(&name);
        if target_path.exists() {
            if entry.file_type()?.is_dir() && target_path.is_dir() {
                move_directory_contents(&source_path, &target_path, false)?;
                if fs::read_dir(&source_path)?.next().is_none() {
                    let _ = fs::remove_dir(&source_path);
                }
            }
            continue;
        }
        match fs::rename(&source_path, &target_path) {
            Ok(()) => {}
            Err(rename_error) if entry.file_type()?.is_file() => {
                fs::copy(&source_path, &target_path).map_err(|_| rename_error)?;
                fs::remove_file(&source_path)?;
            }
            Err(rename_error) if entry.file_type()?.is_dir() => {
                move_directory_contents(&source_path, &target_path, false)
                    .map_err(|_| rename_error)?;
                if fs::read_dir(&source_path)?.next().is_none() {
                    fs::remove_dir(&source_path)?;
                }
            }
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_overflow_is_retired_and_unrecognized_sidecars_are_untouched() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join(MEMORY_FILE);
        fs::write(&path, "current").unwrap();
        for index in 0..RECOVERY_MAX_COUNT + 2 {
            fs::write(
                recovery_path(&path, "recovery"),
                format!("snapshot-{index}"),
            )
            .unwrap();
        }
        let unrelated = root
            .path()
            .join(format!(".{MEMORY_FILE}.recovery-not-hermes"));
        fs::write(&unrelated, "leave me alone").unwrap();

        prune_recovery_files(&path, 0);

        let names = fs::read_dir(root.path())
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().to_string())
            .collect::<Vec<_>>();
        assert!(
            names
                .iter()
                .filter(|name| {
                    is_recovery_artifact_name(name, MEMORY_FILE, "recovery").is_some()
                })
                .count()
                < RECOVERY_MAX_COUNT
        );
        assert!(
            names
                .iter()
                .any(|name| name.starts_with(&format!(".{MEMORY_FILE}.retired-")))
        );
        assert_eq!(fs::read_to_string(unrelated).unwrap(), "leave me alone");
    }
}
