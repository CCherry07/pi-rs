use std::ffi::OsStr;
use std::io::Read;
use std::path::{Path, PathBuf};

use pi_session_store::{
    HistoryError, SESSION_SCHEMA_VERSION, SessionBackendSpec, SessionDocument, SessionRepository,
    SessionStore, SessionSummary, decode_header_line, validate_session_id,
};
use pi_utils::time::unix_timestamp_ms as now_ms;

use crate::backend::JsonlJournalBackend;
use crate::paths::comparable_path;
use crate::store::{JsonlSessionMetadata, open_jsonl_handle, read_jsonl};

const PARALLEL_LOOKUP_MIN_FILES: usize = 64;
const MAX_LOOKUP_WORKERS: usize = 8;

#[derive(Clone)]
pub struct JsonlSessionRepo {
    sessions_root: PathBuf,
}

/// A fresh UUID and its Pi-compatible location; allocation performs no writes
/// or history enumeration. The session still materializes its file lazily.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewSessionTarget {
    pub id: String,
    pub cwd: PathBuf,
    pub path: PathBuf,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ExactSessionIdResolution {
    Existing(JsonlSessionMetadata),
    New {
        id: String,
        cwd: PathBuf,
        path: PathBuf,
    },
}

impl JsonlSessionRepo {
    pub fn new(sessions_root: impl Into<PathBuf>) -> Self {
        Self {
            sessions_root: sessions_root.into(),
        }
    }

    pub fn sessions_root(&self) -> &Path {
        &self.sessions_root
    }

    pub fn allocate_new(&self, cwd: impl AsRef<Path>) -> Result<NewSessionTarget, HistoryError> {
        let cwd = absolute_path(cwd.as_ref())?;
        let directory = self.session_directory(&cwd)?;
        new_target_in(directory, cwd, uuid::Uuid::now_v7().to_string())
    }

    /// Allocates a fresh UUID and timestamped `.jsonl` path inside an explicit
    /// single-segment bucket directory under `sessions_root`.
    pub fn allocate_new_in_bucket(
        &self,
        bucket: &str,
        cwd: impl AsRef<Path>,
    ) -> Result<NewSessionTarget, HistoryError> {
        let directory = self.bucket_directory(bucket)?;
        new_target_in(
            directory,
            absolute_path(cwd.as_ref())?,
            uuid::Uuid::now_v7().to_string(),
        )
    }

    /// Allocates a fresh UUID and timestamped `.jsonl` path directly inside `directory`
    /// without adding a cwd or bucket subdirectory.
    pub fn allocate_new_in_directory(
        directory: impl AsRef<Path>,
        cwd: impl AsRef<Path>,
    ) -> Result<NewSessionTarget, HistoryError> {
        let directory = absolute_path(directory.as_ref())?;
        new_target_in(
            directory,
            absolute_path(cwd.as_ref())?,
            uuid::Uuid::now_v7().to_string(),
        )
    }

    /// Resolves Pi's project-scoped `--session-id` contract without writing
    /// a directory or session file for a missing ID.
    pub fn resolve_exact_id(
        &self,
        cwd: impl AsRef<Path>,
        id: &str,
    ) -> Result<ExactSessionIdResolution, HistoryError> {
        validate_session_id(id)?;
        let cwd = absolute_path(cwd.as_ref())?;
        let directory = self.session_directory(&cwd)?;
        resolve_exact_id_in_dir(directory, cwd, id)
    }

    /// Resolves `--session-id` inside an explicit single-segment bucket directory under `sessions_root`.
    pub fn resolve_exact_id_in_bucket(
        &self,
        bucket: &str,
        cwd: impl AsRef<Path>,
        id: &str,
    ) -> Result<ExactSessionIdResolution, HistoryError> {
        validate_session_id(id)?;
        let directory = self.bucket_directory(bucket)?;
        resolve_exact_id_in_dir(directory, absolute_path(cwd.as_ref())?, id)
    }

    /// Resolves `--session-id` directly inside `directory` without adding a bucket subdirectory.
    pub fn resolve_exact_id_in_directory(
        directory: impl AsRef<Path>,
        cwd: impl AsRef<Path>,
        id: &str,
    ) -> Result<ExactSessionIdResolution, HistoryError> {
        validate_session_id(id)?;
        let directory = absolute_path(directory.as_ref())?;
        resolve_exact_id_in_dir(directory, absolute_path(cwd.as_ref())?, id)
    }

    fn session_directory(&self, cwd: &Path) -> Result<PathBuf, HistoryError> {
        Ok(absolute_path(&self.sessions_root)?.join(jsonl_session_directory_name(cwd)))
    }

    fn bucket_directory(&self, bucket: &str) -> Result<PathBuf, HistoryError> {
        validate_bucket_name(bucket)?;
        Ok(absolute_path(&self.sessions_root)?.join(bucket))
    }
}

impl SessionRepository for JsonlSessionRepo {
    fn list(&self) -> Result<Vec<SessionSummary>, HistoryError> {
        if !self.sessions_root.exists() {
            return Ok(Vec::new());
        }
        let mut summaries = Vec::new();
        let mut line_buf = Vec::with_capacity(512);
        let mut dirs = vec![self.sessions_root.clone()];
        while let Some(dir) = dirs.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.filter_map(Result::ok) {
                let path = entry.path();
                if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                    if path.parent() == Some(self.sessions_root.as_path()) {
                        dirs.push(path);
                    }
                    continue;
                }
                if path.extension() != Some(OsStr::new("jsonl")) {
                    continue;
                }
                let Ok(mut file) = std::fs::File::open(&path) else {
                    continue;
                };
                if read_first_line_bytes(&mut file, &mut line_buf).is_none() {
                    continue;
                }
                let Ok(header) = decode_header_line(&line_buf, 1) else {
                    continue;
                };
                let modified_at = file
                    .metadata()
                    .ok()
                    .and_then(|metadata| metadata.modified().ok())
                    .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                    .map_or(0.0, |duration| duration.as_secs_f64() * 1_000.0);
                summaries.push(SessionSummary {
                    id: header.id,
                    created_at: header.created_at,
                    modified_at,
                    source_format: SESSION_SCHEMA_VERSION,
                    storage_key: Some(comparable_path(&path).to_string_lossy().into_owned()),
                    session_file: Some(path),
                    parent_session_id: header.parent_session_id,
                    metadata: header.metadata,
                    wire_fields: header.extra,
                });
            }
        }
        summaries.sort_by(|left, right| {
            right
                .modified_at
                .total_cmp(&left.modified_at)
                .then_with(|| left.id.cmp(&right.id))
        });
        Ok(summaries)
    }

    fn create_backend_spec(&self, session_id: &str) -> Result<SessionBackendSpec, HistoryError> {
        validate_session_id(session_id)?;
        let root = absolute_path(&self.sessions_root)?;
        let path = root.join(format!(
            "{}_{session_id}.jsonl",
            session_timestamp(now_ms())
        ));
        Ok(JsonlJournalBackend::deferred_spec(path))
    }

    fn open(&self, locator: &str) -> Result<SessionStore, HistoryError> {
        open_jsonl_handle(locator)
    }

    fn read_document(&self, locator: &str) -> Result<SessionDocument, HistoryError> {
        read_jsonl(locator)
    }

    fn normalize_locator(&self, locator: &str) -> String {
        comparable_path(Path::new(locator))
            .to_string_lossy()
            .into_owned()
    }

    fn delete(&self, locator: &str) -> Result<bool, HistoryError> {
        match std::fs::remove_file(locator) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error.into()),
        }
    }
}

fn new_target_in(
    directory: PathBuf,
    cwd: PathBuf,
    id: String,
) -> Result<NewSessionTarget, HistoryError> {
    let path = directory.join(format!("{}_{}.jsonl", session_timestamp(now_ms()), id));
    Ok(NewSessionTarget { id, cwd, path })
}

fn resolve_exact_id_in_dir(
    directory: PathBuf,
    cwd: PathBuf,
    id: &str,
) -> Result<ExactSessionIdResolution, HistoryError> {
    if let Some(metadata) = find_exact_metadata(&directory, id)? {
        return Ok(ExactSessionIdResolution::Existing(metadata));
    }
    let NewSessionTarget { id, cwd, path } = new_target_in(directory, cwd, id.to_string())?;
    Ok(ExactSessionIdResolution::New { id, cwd, path })
}

fn validate_bucket_name(bucket: &str) -> Result<(), HistoryError> {
    if bucket.is_empty() || bucket == "." || bucket == ".." || bucket.contains(['/', '\\', '\0']) {
        return Err(HistoryError::InvalidPayload(format!(
            "invalid session bucket name: {bucket:?}"
        )));
    }
    Ok(())
}

fn find_exact_metadata(
    directory: &Path,
    id: &str,
) -> Result<Option<JsonlSessionMetadata>, HistoryError> {
    if !directory.exists() {
        return Ok(None);
    }
    let entries = std::fs::read_dir(directory)?
        .filter_map(Result::ok)
        .filter(|entry| Path::new(&entry.file_name()).extension() == Some(OsStr::new("jsonl")))
        .collect::<Vec<_>>();
    let workers = if entries.len() < PARALLEL_LOOKUP_MIN_FILES {
        1
    } else {
        std::thread::available_parallelism()
            .map_or(1, usize::from)
            .min(MAX_LOOKUP_WORKERS)
    };
    latest_matching_entry(&entries, id, workers)
}

fn latest_matching_entry(
    entries: &[std::fs::DirEntry],
    id: &str,
    workers: usize,
) -> Result<Option<JsonlSessionMetadata>, HistoryError> {
    if entries.is_empty() {
        return Ok(None);
    }
    if workers <= 1 {
        return Ok(latest_in_chunk(entries, id));
    }
    std::thread::scope(|scope| {
        let mut chunks = entries.chunks(entries.len().div_ceil(workers));
        let first = chunks.next().expect("nonempty directory entries");
        let pending = chunks
            .map(|chunk| scope.spawn(move || latest_in_chunk(chunk, id)))
            .collect::<Vec<_>>();
        let mut latest = latest_in_chunk(first, id);
        for worker in pending {
            let candidate = worker.join().map_err(|_| {
                HistoryError::Storage("session header lookup worker panicked".into())
            })?;
            select_newer(&mut latest, candidate);
        }
        Ok(latest)
    })
}

fn latest_in_chunk(entries: &[std::fs::DirEntry], id: &str) -> Option<JsonlSessionMetadata> {
    let mut latest = None;
    let mut line_buf = Vec::with_capacity(512);
    let id_bytes = id.as_bytes();
    for entry in entries {
        if !entry.file_type().is_ok_and(|kind| !kind.is_dir()) {
            continue;
        }
        let path = entry.path();
        let Ok(mut file) = std::fs::File::open(&path) else {
            continue;
        };
        if read_first_line_bytes(&mut file, &mut line_buf).is_none() {
            continue;
        }
        if !line_buf.contains(&b'\\') && !contains_subslice(&line_buf, id_bytes) {
            continue;
        }
        let Ok(header) = decode_header_line(&line_buf, 1) else {
            continue;
        };
        if header.id != id {
            continue;
        }
        let modified_at = file
            .metadata()
            .ok()
            .and_then(|metadata| metadata.modified().ok())
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0.0, |duration| duration.as_secs_f64() * 1_000.0);
        let cwd = header.wire_field_as::<PathBuf>("cwd").ok().flatten();
        select_newer(
            &mut latest,
            Some(JsonlSessionMetadata {
                id: header.id,
                created_at: header.created_at,
                cwd,
                path,
                modified_at,
                source_format: SESSION_SCHEMA_VERSION,
                parent_session_id: header.parent_session_id,
                metadata: header.metadata,
            }),
        );
    }
    latest
}

fn select_newer(
    latest: &mut Option<JsonlSessionMetadata>,
    candidate: Option<JsonlSessionMetadata>,
) {
    if let Some(candidate) = candidate
        && latest
            .as_ref()
            .is_none_or(|previous| candidate.modified_at > previous.modified_at)
    {
        *latest = Some(candidate);
    }
}

fn read_first_line_bytes(file: &mut std::fs::File, buf: &mut Vec<u8>) -> Option<()> {
    buf.clear();
    let mut chunk = [0_u8; 512];
    loop {
        match file.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => {
                let slice = &chunk[..read];
                if let Some(pos) = slice.iter().position(|&b| b == b'\n') {
                    buf.extend_from_slice(&slice[..pos]);
                    break;
                }
                buf.extend_from_slice(slice);
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
    }
    if buf.ends_with(b"\r") {
        buf.pop();
    }
    (!buf.is_empty()).then_some(())
}

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    needle.is_empty()
        || haystack
            .windows(needle.len())
            .any(|window| window == needle)
}

fn absolute_path(path: &Path) -> Result<PathBuf, HistoryError> {
    std::path::absolute(path).map_err(HistoryError::from)
}

fn jsonl_session_directory_name(cwd: &Path) -> String {
    let raw = cwd.to_string_lossy();
    let (prefix, remainder) = if let Some(network) = raw.strip_prefix(r"\\?\UNC\") {
        ("-", network)
    } else {
        let path = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
        ("", path.strip_prefix(['/', '\\']).unwrap_or(path))
    };
    let encoded = remainder.replace(['/', '\\', ':'], "-");
    format!("--{prefix}{encoded}--")
}

fn session_timestamp(timestamp_ms: i64) -> String {
    let seconds = timestamp_ms.div_euclid(1000);
    let milliseconds = timestamp_ms.rem_euclid(1000);
    let days = seconds.div_euclid(86_400);
    let seconds_of_day = seconds.rem_euclid(86_400);
    let hour = seconds_of_day / 3_600;
    let minute = seconds_of_day % 3_600 / 60;
    let second = seconds_of_day % 60;
    let (year, month, day) = civil_date_from_unix_days(days);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}-{minute:02}-{second:02}-{milliseconds:03}Z")
}

fn civil_date_from_unix_days(days: i64) -> (i64, i64, i64) {
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let mut year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = month_prime + if month_prime < 10 { 3 } else { -9 };
    year += i64::from(month <= 2);
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use pi_session_store::SessionHeader;

    use super::*;
    use crate::store::create_jsonl;

    #[test]
    fn windows_extended_paths_encode_like_regular_windows_paths() {
        for (normal, extended, expected) in [
            (
                r"C:\work\project",
                r"\\?\C:\work\project",
                "--C--work-project--",
            ),
            (
                r"\\server\share\project",
                r"\\?\UNC\server\share\project",
                "---server-share-project--",
            ),
        ] {
            assert_eq!(jsonl_session_directory_name(Path::new(normal)), expected);
            assert_eq!(jsonl_session_directory_name(Path::new(extended)), expected);
        }
    }

    #[test]
    fn allocating_new_id_is_pure_and_uses_the_existing_project_layout() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("sessions");
        let repo = JsonlSessionRepo::new(&root);
        let cwd = directory.path().join("workspace");
        let first = repo.allocate_new(&cwd).unwrap();
        let second = repo.allocate_new(&cwd).unwrap();
        assert_ne!(first.id, second.id);
        assert_eq!(
            uuid::Uuid::parse_str(&first.id).unwrap().get_version_num(),
            7
        );
        assert_eq!(first.cwd, std::path::absolute(cwd).unwrap());
        assert_eq!(first.path.parent(), second.path.parent());
        assert!(
            first
                .path
                .file_name()
                .unwrap()
                .to_string_lossy()
                .ends_with(&format!("_{}.jsonl", first.id))
        );
        assert!(!root.exists());
    }

    #[test]
    fn serial_and_parallel_lookup_preserve_header_matching_and_stable_ties() {
        use std::fs::{File, FileTimes};
        use std::time::{Duration, UNIX_EPOCH};

        let directory = tempfile::tempdir().unwrap();
        let repo = JsonlSessionRepo::new(directory.path().join("sessions"));
        let cwd = directory.path().join("workspace");
        let root = repo.session_directory(&cwd).unwrap();
        std::fs::create_dir_all(&root).unwrap();
        let mut matching = Vec::new();
        for index in 0..132 {
            let path = root.join(format!("renamed-{index}.jsonl"));
            let id = if index == 5 || index == 130 {
                "wanted"
            } else {
                "other"
            };
            drop(create_jsonl(&path, SessionHeader::new(id)).unwrap());
            File::open(&path)
                .unwrap()
                .set_times(FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(100)))
                .unwrap();
            if id == "wanted" {
                matching.push(path);
            }
        }
        std::fs::write(root.join("broken.jsonl"), "not JSON\n").unwrap();
        std::fs::create_dir(root.join("folder.jsonl")).unwrap();
        let entries = std::fs::read_dir(&root)
            .unwrap()
            .map(Result::unwrap)
            .collect::<Vec<_>>();
        let first = entries
            .iter()
            .find(|entry| matching.contains(&entry.path()))
            .unwrap()
            .path();
        for workers in [1, 4] {
            assert_eq!(
                latest_matching_entry(&entries, "wanted", workers)
                    .unwrap()
                    .unwrap()
                    .path,
                first
            );
            assert!(
                latest_matching_entry(&entries, "missing", workers)
                    .unwrap()
                    .is_none()
            );
        }
        File::open(&matching[1])
            .unwrap()
            .set_times(FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(200)))
            .unwrap();
        assert!(matches!(repo.resolve_exact_id(&cwd, "wanted").unwrap(),
            ExactSessionIdResolution::Existing(metadata) if metadata.path == matching[1]));
        std::fs::remove_file(&matching[1]).unwrap();
        for workers in [1, 4] {
            assert_eq!(
                latest_matching_entry(&entries, "wanted", workers)
                    .unwrap()
                    .unwrap()
                    .path,
                matching[0]
            );
        }
    }

    #[test]
    #[cfg(unix)]
    fn lookup_and_allocation_work_in_a_readonly_directory() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().unwrap();
        let repo = JsonlSessionRepo::new(directory.path().join("sessions"));
        let target = repo.allocate_new(directory.path()).unwrap();
        drop(create_jsonl(&target.path, SessionHeader::new(&target.id)).unwrap());
        let parent = target.path.parent().unwrap();
        std::fs::set_permissions(&target.path, std::fs::Permissions::from_mode(0o444)).unwrap();
        std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o555)).unwrap();
        assert!(
            matches!(repo.resolve_exact_id(&target.cwd, &target.id).unwrap(),
            ExactSessionIdResolution::Existing(metadata) if metadata.path == target.path)
        );
        let fresh = repo.allocate_new(&target.cwd).unwrap();
        assert!(!fresh.path.exists());
        assert_eq!(std::fs::read_dir(parent).unwrap().count(), 1);
        std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn exact_id_resolution_is_project_scoped_and_does_not_materialize_new_sessions() {
        let directory = tempfile::tempdir().unwrap();
        let repo = JsonlSessionRepo::new(directory.path().join("sessions"));
        let first_project = directory.path().join("workspace/first");
        let second_project = directory.path().join("workspace/second");

        let new = repo
            .resolve_exact_id(&first_project, "botmux-session")
            .unwrap();
        let ExactSessionIdResolution::New { id, cwd, path } = new else {
            panic!("missing id should resolve to a deferred new session");
        };
        assert_eq!(id, "botmux-session");
        assert_eq!(cwd, std::path::absolute(&first_project).unwrap());
        assert!(path.to_string_lossy().ends_with("_botmux-session.jsonl"));
        assert!(!path.exists());
        assert!(!directory.path().join("sessions").exists());

        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let existing_path = path.clone();
        create_jsonl(&existing_path, SessionHeader::new("botmux-session")).unwrap();
        assert!(matches!(
            repo.resolve_exact_id(&first_project, "botmux-session")
                .unwrap(),
            ExactSessionIdResolution::Existing(metadata) if metadata.path == existing_path
        ));
        assert!(matches!(
            repo.resolve_exact_id(&second_project, "botmux-session")
                .unwrap(),
            ExactSessionIdResolution::New { .. }
        ));
    }

    #[test]
    fn timestamp_matches_javascript_iso_filename_shape() {
        assert_eq!(
            session_timestamp(1_767_225_600_000),
            "2026-01-01T00-00-00-000Z"
        );
    }

    #[test]
    fn exact_id_resolution_handles_json_escaped_ids_and_headers_over_512_bytes() {
        let directory = tempfile::tempdir().unwrap();
        let repo = JsonlSessionRepo::new(directory.path().join("sessions"));
        let cwd = directory.path().join("workspace");
        let root = repo.session_directory(&cwd).unwrap();
        std::fs::create_dir_all(&root).unwrap();

        let escaped_path = root.join("escaped.jsonl");
        let mut escaped_src = SessionHeader::new("wanted");
        escaped_src
            .set_wire_field_value("cwd", Some(&std::path::absolute(&cwd).unwrap()))
            .unwrap();
        let base_header = serde_json::to_string(&escaped_src).unwrap();
        let escaped_header = base_header.replacen("\"wanted\"", "\"\\u0077anted\"", 1);
        assert_ne!(base_header, escaped_header);
        std::fs::write(&escaped_path, format!("{escaped_header}\n")).unwrap();
        assert!(matches!(
            repo.resolve_exact_id(&cwd, "wanted").unwrap(),
            ExactSessionIdResolution::Existing(metadata) if metadata.path == escaped_path
        ));

        let long_path = root.join("long.jsonl");
        let mut long_header = SessionHeader::new("long-id");
        long_header
            .set_wire_field_value("cwd", Some(&std::path::absolute(&cwd).unwrap()))
            .unwrap();
        long_header.metadata = Some(std::sync::Arc::from(
            serde_json::value::to_raw_value(&serde_json::json!({ "padding": "p".repeat(1024) }))
                .unwrap(),
        ));
        drop(create_jsonl(&long_path, long_header).unwrap());
        assert!(matches!(
            repo.resolve_exact_id(&cwd, "long-id").unwrap(),
            ExactSessionIdResolution::Existing(metadata) if metadata.path == long_path
        ));
    }

    #[test]
    fn bucket_and_directory_allocation_and_lookup_isolate_sessions_and_reject_traversal() {
        let directory = tempfile::tempdir().unwrap();
        let sessions_root = directory.path().join("sessions");
        let cwd = directory.path().join("repo");
        let custom_dir = directory.path().join("custom-sessions");
        std::fs::create_dir_all(&cwd).unwrap();
        let repo = JsonlSessionRepo::new(&sessions_root);

        for invalid in ["", ".", "..", "a/b", "a\\b", "bad\0name"] {
            assert!(repo.allocate_new_in_bucket(invalid, &cwd).is_err());
            assert!(
                repo.resolve_exact_id_in_bucket(invalid, &cwd, "sid")
                    .is_err()
            );
        }

        let bucket_target = repo
            .allocate_new_in_bucket("--workspace-review--", &cwd)
            .unwrap();
        assert_eq!(
            bucket_target.path.parent(),
            Some(sessions_root.join("--workspace-review--").as_path())
        );

        let ExactSessionIdResolution::New { path: rev_path, .. } = repo
            .resolve_exact_id_in_bucket("--workspace-review--", &cwd, "shared-id")
            .unwrap()
        else {
            panic!("expected new session in review bucket");
        };
        assert_eq!(
            rev_path.parent(),
            Some(sessions_root.join("--workspace-review--").as_path())
        );
        std::fs::create_dir_all(rev_path.parent().unwrap()).unwrap();
        drop(create_jsonl(&rev_path, SessionHeader::new("shared-id")).unwrap());

        assert!(matches!(
            repo.resolve_exact_id_in_bucket("--workspace-review--", &cwd, "shared-id")
                .unwrap(),
            ExactSessionIdResolution::Existing(meta) if meta.path == rev_path
        ));
        assert!(matches!(
            repo.resolve_exact_id_in_bucket("--workspace-impl--", &cwd, "shared-id")
                .unwrap(),
            ExactSessionIdResolution::New { path, .. }
                if path.parent() == Some(sessions_root.join("--workspace-impl--").as_path())
        ));

        let custom_target = JsonlSessionRepo::allocate_new_in_directory(&custom_dir, &cwd).unwrap();
        assert_eq!(custom_target.path.parent(), Some(custom_dir.as_path()));
        std::fs::create_dir_all(&custom_dir).unwrap();
        drop(create_jsonl(&custom_target.path, SessionHeader::new(&custom_target.id)).unwrap());
        assert!(matches!(
            JsonlSessionRepo::resolve_exact_id_in_directory(&custom_dir, &cwd, &custom_target.id)
                .unwrap(),
            ExactSessionIdResolution::Existing(meta) if meta.path == custom_target.path
        ));
    }
}
