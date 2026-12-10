use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

use fs2::FileExt;
use pi_daemon::canonical_args_hash;
use serde::{Deserialize, Serialize};
use serde_json::Value;

const EPOCH_MS_CUTOFF_THRESHOLD: i64 = 1_000_000_000_000;

/// Metadata describing a daemon-managed Git worktree created lazily via `workspace_enter`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ManagedWorktree {
    pub workspace_name: String,
    pub session_id: String,
    pub short_session_id: String,
    pub repo_root: PathBuf,
    pub worktree_path: PathBuf,
    pub branch: String,
    pub base_ref: String,
    pub base_commit: String,
    pub created_at_ms: i64,
    pub last_accessed_at_ms: i64,
}

/// Manages lazy isolated Git worktrees under `<agent_dir>/daemon/worktrees/<workspace>/<session-short-id>`.
#[derive(Debug, Clone)]
pub struct ManagedWorktreeService {
    worktrees_root: PathBuf,
}

impl ManagedWorktreeService {
    pub fn new(agent_dir: impl Into<PathBuf>) -> Self {
        Self {
            worktrees_root: agent_dir.into().join("daemon").join("worktrees"),
        }
    }

    pub fn with_worktrees_root(worktrees_root: impl Into<PathBuf>) -> Self {
        Self {
            worktrees_root: worktrees_root.into(),
        }
    }

    pub fn worktrees_root(&self) -> &Path {
        &self.worktrees_root
    }

    /// Idempotently reuses or creates an isolated Git worktree for `(workspace_name, session_id)`
    /// on branch `pi/<session-short-id>`.
    ///
    /// Base-branch resolution chain:
    /// 1. Explicit `base_ref_override` (e.g. `workspaces.json` `baseRef`)
    /// 2. `refs/remotes/origin/HEAD`
    /// 3. Local or remote `main` / `master`
    /// 4. Current `HEAD`
    pub fn ensure_worktree(
        &self,
        workspace_name: &str,
        repo_root: &Path,
        base_ref_override: Option<&str>,
        session_id: &str,
    ) -> Result<ManagedWorktree, String> {
        let safe_workspace = sanitize_workspace_segment(workspace_name)?;
        let short_id = derive_short_session_id(session_id)?;
        let canonical_repo = resolve_git_repo_root(repo_root)?;
        let now_ms = pi_utils::time::unix_timestamp_ms();

        let _lock = self.acquire_service_lock()?;
        let workspace_dir = self.worktrees_root.join(&safe_workspace);
        ensure_private_dir(&workspace_dir)?;

        let worktree_path = workspace_dir.join(&short_id);
        let meta_path = metadata_sidecar_path(&workspace_dir, &short_id);
        let branch = format!("pi/{short_id}");

        if worktree_path.exists() {
            if !is_valid_git_worktree(&worktree_path) {
                return Err(format!(
                    "managed worktree path {} exists but is not a valid Git worktree",
                    worktree_path.display()
                ));
            }
            if let Some(mut existing) = read_metadata_sidecar(&meta_path)? {
                if existing.session_id != session_id.trim() {
                    return Err(format!(
                        "worktree short-id collision at {} between sessions {:?} and {:?}",
                        worktree_path.display(),
                        existing.session_id,
                        session_id.trim()
                    ));
                }
                if existing.repo_root != canonical_repo {
                    return Err(format!(
                        "worktree {} is bound to repository {}, cannot rebind to {}",
                        worktree_path.display(),
                        existing.repo_root.display(),
                        canonical_repo.display()
                    ));
                }
                existing.last_accessed_at_ms = now_ms;
                write_metadata_sidecar(&meta_path, &existing)?;
                return Ok(existing);
            }

            let head_commit = git_stdout(&worktree_path, &["rev-parse", "HEAD"])?;
            let recovered = ManagedWorktree {
                workspace_name: workspace_name.trim().to_owned(),
                session_id: session_id.trim().to_owned(),
                short_session_id: short_id,
                repo_root: canonical_repo,
                worktree_path,
                branch,
                base_ref: "HEAD".to_owned(),
                base_commit: head_commit,
                created_at_ms: now_ms,
                last_accessed_at_ms: now_ms,
            };
            write_metadata_sidecar(&meta_path, &recovered)?;
            return Ok(recovered);
        }

        let (resolved_base_ref, base_commit) =
            resolve_base_branch(&canonical_repo, base_ref_override)?;

        // Prune stale administrative records if an old worktree directory was removed externally.
        let _ = git_output(&canonical_repo, &["worktree", "prune"]);

        let branch_ref = format!("refs/heads/{branch}");
        let branch_exists = git_succeeds(
            &canonical_repo,
            &["show-ref", "--verify", "--quiet", &branch_ref],
        );
        let wt_arg = worktree_path.to_str().ok_or_else(|| {
            format!(
                "managed worktree path is not valid UTF-8: {}",
                worktree_path.display()
            )
        })?;

        if branch_exists {
            git_stdout(&canonical_repo, &["worktree", "add", wt_arg, &branch])?;
        } else {
            git_stdout(
                &canonical_repo,
                &["worktree", "add", "-b", &branch, wt_arg, &base_commit],
            )?;
        }

        let canonical_wt = fs::canonicalize(&worktree_path).unwrap_or(worktree_path);
        let created = ManagedWorktree {
            workspace_name: workspace_name.trim().to_owned(),
            session_id: session_id.trim().to_owned(),
            short_session_id: short_id,
            repo_root: canonical_repo,
            worktree_path: canonical_wt,
            branch,
            base_ref: resolved_base_ref,
            base_commit,
            created_at_ms: now_ms,
            last_accessed_at_ms: now_ms,
        };
        write_metadata_sidecar(&meta_path, &created)?;
        Ok(created)
    }

    /// Lists all active daemon-managed worktrees sorted deterministically by `(workspace_name, short_session_id)`.
    pub fn list(&self) -> Result<Vec<ManagedWorktree>, String> {
        if !self.worktrees_root.exists() {
            return Ok(Vec::new());
        }
        let _lock = self.acquire_service_lock()?;
        let mut items = Vec::new();
        for (_meta_path, record) in self.scan_metadata_entries()? {
            if record.worktree_path.is_dir() {
                items.push(record);
            }
        }
        items.sort_by(|left, right| {
            (&left.workspace_name, &left.short_session_id)
                .cmp(&(&right.workspace_name, &right.short_session_id))
        });
        Ok(items)
    }

    /// Removes clean idle worktrees while strictly preserving any worktree with
    /// uncommitted/untracked changes (`git status --porcelain` non-empty) or unmerged commits
    /// ahead of its base commit (`git rev-list --count <base_commit>..HEAD > 0`).
    ///
    /// `idle_cutoff_ms` accepts either:
    /// - an idle age duration in milliseconds (`0` prunes all clean worktrees; `86_400_000` prunes
    ///   clean worktrees idle for at least 24h), or
    /// - an absolute Unix epoch millisecond cutoff (`>= 1_000_000_000_000`).
    pub fn prune_clean_idle(&self, idle_cutoff_ms: i64) -> Result<Vec<ManagedWorktree>, String> {
        self.prune_clean_idle_at(idle_cutoff_ms, pi_utils::time::unix_timestamp_ms())
    }

    pub fn prune_clean_idle_at(
        &self,
        idle_cutoff_ms: i64,
        now_ms: i64,
    ) -> Result<Vec<ManagedWorktree>, String> {
        if !self.worktrees_root.exists() {
            return Ok(Vec::new());
        }
        let max_last_accessed_ms = if idle_cutoff_ms >= EPOCH_MS_CUTOFF_THRESHOLD {
            idle_cutoff_ms
        } else if idle_cutoff_ms <= 0 {
            now_ms
        } else {
            now_ms.saturating_sub(idle_cutoff_ms)
        };

        let _lock = self.acquire_service_lock()?;
        let mut pruned = Vec::new();
        for (meta_path, record) in self.scan_metadata_entries()? {
            if !record.worktree_path.exists() {
                let _ = fs::remove_file(&meta_path);
                continue;
            }
            if record.last_accessed_at_ms > max_last_accessed_ms {
                continue;
            }
            if !is_worktree_strictly_clean(&record) {
                continue;
            }

            let Some(wt_arg) = record.worktree_path.to_str() else {
                continue;
            };
            if git_stdout(&record.repo_root, &["worktree", "remove", wt_arg]).is_err() {
                // Fail closed if Git refuses removal for any reason.
                continue;
            }

            // Delete the `pi/<short-id>` branch only if its tip is still identical to `base_commit`.
            let branch_ref = format!("refs/heads/{}", record.branch);
            if let Ok(branch_tip) =
                git_stdout(&record.repo_root, &["rev-parse", "--verify", &branch_ref])
                && branch_tip == record.base_commit
            {
                let _ = git_output(&record.repo_root, &["branch", "-D", &record.branch]);
            }

            let _ = fs::remove_file(&meta_path);
            pruned.push(record);
        }

        pruned.sort_by(|left, right| {
            (&left.workspace_name, &left.short_session_id)
                .cmp(&(&right.workspace_name, &right.short_session_id))
        });
        Ok(pruned)
    }

    fn acquire_service_lock(&self) -> Result<File, String> {
        ensure_private_dir(&self.worktrees_root)?;
        let lock_path = self.worktrees_root.join(".worktrees.lock");
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock_path)
            .map_err(|err| format!("failed to open {}: {err}", lock_path.display()))?;
        file.lock_exclusive()
            .map_err(|err| format!("failed to lock {}: {err}", lock_path.display()))?;
        Ok(file)
    }

    fn scan_metadata_entries(&self) -> Result<Vec<(PathBuf, ManagedWorktree)>, String> {
        let mut results = Vec::new();
        let workspace_dirs = match fs::read_dir(&self.worktrees_root) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(results),
            Err(err) => {
                return Err(format!(
                    "failed to read {}: {err}",
                    self.worktrees_root.display()
                ));
            }
        };

        for ws_entry in workspace_dirs {
            let ws_entry =
                ws_entry.map_err(|err| format!("failed reading worktree root entry: {err}"))?;
            let ws_path = ws_entry.path();
            if !ws_path.is_dir() {
                continue;
            }
            let entries = fs::read_dir(&ws_path)
                .map_err(|err| format!("failed to read {}: {err}", ws_path.display()))?;
            for entry in entries {
                let entry =
                    entry.map_err(|err| format!("failed reading {}: {err}", ws_path.display()))?;
                let file_name = entry.file_name();
                let Some(name_str) = file_name.to_str() else {
                    continue;
                };
                if !name_str.starts_with('.') || !name_str.ends_with(".meta.json") {
                    continue;
                }
                let meta_path = entry.path();
                if let Some(record) = read_metadata_sidecar(&meta_path)? {
                    results.push((meta_path, record));
                }
            }
        }

        Ok(results)
    }
}

pub(crate) fn ensure_private_dir(path: &Path) -> Result<(), String> {
    fs::create_dir_all(path)
        .map_err(|err| format!("failed to create directory {}: {err}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).map_err(|err| {
            format!(
                "failed to set 0700 permissions on {}: {err}",
                path.display()
            )
        })?;
    }
    Ok(())
}

fn metadata_sidecar_path(workspace_dir: &Path, short_id: &str) -> PathBuf {
    workspace_dir.join(format!(".{short_id}.meta.json"))
}

fn read_metadata_sidecar(path: &Path) -> Result<Option<ManagedWorktree>, String> {
    match fs::read_to_string(path) {
        Ok(raw) => serde_json::from_str::<ManagedWorktree>(&raw)
            .map(Some)
            .map_err(|err| format!("corrupt worktree metadata {}: {err}", path.display())),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(format!("failed to read {}: {err}", path.display())),
    }
}

fn write_metadata_sidecar(path: &Path, record: &ManagedWorktree) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| format!("invalid metadata path: {}", path.display()))?;
    let bytes = serde_json::to_vec_pretty(record)
        .map_err(|err| format!("failed to serialize worktree metadata: {err}"))?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)
        .map_err(|err| format!("failed to create temp file in {}: {err}", parent.display()))?;
    temp.write_all(&bytes)
        .map_err(|err| format!("failed to write temp metadata: {err}"))?;
    temp.flush()
        .map_err(|err| format!("failed to flush temp metadata: {err}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = temp
            .as_file()
            .set_permissions(fs::Permissions::from_mode(0o600));
    }
    temp.persist(path)
        .map_err(|err| format!("failed to persist {}: {}", path.display(), err.error))?;
    Ok(())
}

fn sanitize_workspace_segment(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("workspace name must not be empty".to_owned());
    }
    if trimmed == "."
        || trimmed == ".."
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains('\0')
    {
        return Err(format!(
            "invalid workspace name {trimmed:?}: path separators and traversal segments are forbidden"
        ));
    }
    let is_plain_safe = !trimmed.starts_with('.')
        && trimmed.len() <= 48
        && trimmed
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'));
    if is_plain_safe {
        return Ok(trimmed.to_owned());
    }

    let mut stem = String::new();
    let mut prev_dash = false;
    for ch in trimmed.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            stem.push(ch);
            prev_dash = false;
        } else if !prev_dash && !stem.is_empty() {
            stem.push('-');
            prev_dash = true;
        }
        if stem.len() >= 32 {
            break;
        }
    }
    let stem = stem.trim_matches('-');
    let stem = if stem.is_empty() { "workspace" } else { stem };
    let digest = short_hex_hash(trimmed);
    Ok(format!("{stem}-{digest}"))
}

fn derive_short_session_id(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("session_id must not be empty".to_owned());
    }
    if trimmed == "."
        || trimmed == ".."
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains('\0')
    {
        return Err(format!(
            "invalid session_id {trimmed:?}: path separators and traversal segments are forbidden"
        ));
    }

    let is_short_safe = !trimmed.starts_with('-')
        && !trimmed.starts_with('.')
        && trimmed.len() <= 20
        && trimmed
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_'));
    if is_short_safe {
        return Ok(trimmed.to_owned());
    }

    let prefix: String = trimmed
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .take(8)
        .collect();
    let prefix = if prefix.is_empty() {
        "sess"
    } else {
        prefix.as_str()
    };
    let digest = short_hex_hash(trimmed);
    Ok(format!("{prefix}-{digest}"))
}

pub(crate) fn short_hex_hash(input: &str) -> String {
    let full = canonical_args_hash(&Value::String(input.to_owned()));
    full[..8].to_owned()
}

fn resolve_git_repo_root(repo_root: &Path) -> Result<PathBuf, String> {
    let canonical = fs::canonicalize(repo_root).map_err(|err| {
        format!(
            "cannot resolve repository path {}: {err}",
            repo_root.display()
        )
    })?;
    let toplevel = git_stdout(&canonical, &["rev-parse", "--show-toplevel"])?;
    fs::canonicalize(Path::new(&toplevel))
        .map_err(|err| format!("cannot canonicalize Git toplevel {toplevel:?}: {err}"))
}

fn resolve_base_branch(
    repo_root: &Path,
    base_ref_override: Option<&str>,
) -> Result<(String, String), String> {
    if let Some(explicit) = base_ref_override.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(commit) = verify_commit_ref(repo_root, explicit) {
            return Ok((explicit.to_owned(), commit));
        }
        let remote_fallback = format!("refs/remotes/origin/{explicit}");
        if let Some(commit) = verify_commit_ref(repo_root, &remote_fallback) {
            return Ok((remote_fallback, commit));
        }
        return Err(format!(
            "configured baseRef {explicit:?} could not be resolved in repository {}",
            repo_root.display()
        ));
    }

    if let Ok(origin_head) = git_stdout(
        repo_root,
        &["symbolic-ref", "--quiet", "refs/remotes/origin/HEAD"],
    ) && let Some(commit) = verify_commit_ref(repo_root, &origin_head)
    {
        return Ok((origin_head, commit));
    }

    for candidate in [
        "refs/heads/main",
        "refs/remotes/origin/main",
        "refs/heads/master",
        "refs/remotes/origin/master",
    ] {
        if let Some(commit) = verify_commit_ref(repo_root, candidate) {
            return Ok((candidate.to_owned(), commit));
        }
    }

    if let Some(commit) = verify_commit_ref(repo_root, "HEAD") {
        return Ok(("HEAD".to_owned(), commit));
    }

    Err(format!(
        "repository {} has no commits to base an isolated worktree on",
        repo_root.display()
    ))
}

fn verify_commit_ref(repo_root: &Path, candidate: &str) -> Option<String> {
    let rev = format!("{candidate}^{{commit}}");
    git_stdout(repo_root, &["rev-parse", "--verify", "--quiet", &rev]).ok()
}

fn is_valid_git_worktree(path: &Path) -> bool {
    path.is_dir()
        && git_stdout(path, &["rev-parse", "--is-inside-work-tree"]).is_ok_and(|out| out == "true")
}

/// Fail-closed cleanliness check: returns `true` ONLY when `git status --porcelain` is completely
/// empty AND `HEAD` has zero commits ahead of `record.base_commit`.
fn is_worktree_strictly_clean(record: &ManagedWorktree) -> bool {
    if !is_valid_git_worktree(&record.worktree_path) {
        return false;
    }
    let Ok(status) = git_stdout(
        &record.worktree_path,
        &["status", "--porcelain", "--untracked-files=all"],
    ) else {
        return false;
    };
    if !status.trim().is_empty() {
        return false;
    }

    let range = format!("{}..HEAD", record.base_commit);
    let Ok(ahead_raw) = git_stdout(&record.worktree_path, &["rev-list", "--count", &range]) else {
        return false;
    };
    let Ok(ahead_count) = ahead_raw.trim().parse::<u64>() else {
        return false;
    };
    ahead_count == 0
}

fn git_output(cwd: &Path, args: &[&str]) -> Result<std::process::Output, String> {
    Command::new("git")
        .current_dir(cwd)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .map_err(|err| format!("failed to spawn git {:?} in {}: {err}", args, cwd.display()))
}

fn git_succeeds(cwd: &Path, args: &[&str]) -> bool {
    git_output(cwd, args).is_ok_and(|out| out.status.success())
}

fn git_stdout(cwd: &Path, args: &[&str]) -> Result<String, String> {
    let output = git_output(cwd, args)?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        return Err(format!(
            "git {:?} in {} failed: {}{}",
            args,
            cwd.display(),
            stderr.trim(),
            if stderr.trim().is_empty() && !stdout.trim().is_empty() {
                stdout.trim()
            } else {
                ""
            }
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_git_test(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .current_dir(dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "Pi Test")
            .env("GIT_AUTHOR_EMAIL", "pi@example.com")
            .env("GIT_COMMITTER_NAME", "Pi Test")
            .env("GIT_COMMITTER_EMAIL", "pi@example.com")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    #[test]
    fn sanitizes_traversal_and_preserves_dirty_or_unmerged_worktrees_on_prune() {
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let agent_dir = root.join("agent");
        let repo = root.join("repo");
        fs::create_dir_all(&repo).unwrap();
        run_git_test(&repo, &["init", "-b", "master"]);
        fs::write(repo.join("README.md"), "v1\n").unwrap();
        run_git_test(&repo, &["add", "."]);
        run_git_test(&repo, &["commit", "-m", "init"]);

        let svc = ManagedWorktreeService::new(&agent_dir);

        // Path traversal must be rejected.
        assert!(svc.ensure_worktree("../escape", &repo, None, "s1").is_err());
        assert!(svc.ensure_worktree("a/b", &repo, None, "s1").is_err());
        assert!(svc.ensure_worktree("ok", &repo, None, "../s1").is_err());
        assert!(
            svc.ensure_worktree("ok", &repo, Some("nonexistent-branch"), "s1")
                .is_err()
        );

        // Fallback chain resolves `refs/heads/master` when no `origin/HEAD` or `main` exists.
        let clean = svc
            .ensure_worktree("svc", &repo, None, "0194f0a1-7b2c-7000-8000-112233445566")
            .unwrap();
        assert_eq!(clean.base_ref, "refs/heads/master");
        assert!(clean.branch.starts_with("pi/0194f0a1-"));

        // Idempotent reuse returns exact same worktree path and branch.
        let reused = svc
            .ensure_worktree("svc", &repo, None, "0194f0a1-7b2c-7000-8000-112233445566")
            .unwrap();
        assert_eq!(clean.worktree_path, reused.worktree_path);
        assert_eq!(clean.branch, reused.branch);

        // Worktree with an unmerged commit (clean `git status`, but ahead of base_commit) MUST survive prune!
        let ahead = svc
            .ensure_worktree("svc", &repo, None, "ahead-committed")
            .unwrap();
        fs::write(ahead.worktree_path.join("README.md"), "v2\n").unwrap();
        run_git_test(&ahead.worktree_path, &["add", "."]);
        run_git_test(&ahead.worktree_path, &["commit", "-m", "agent fix"]);
        assert_eq!(
            run_git_test(&ahead.worktree_path, &["status", "--porcelain"]),
            ""
        );

        // Worktree with an untracked file MUST also survive prune!
        let untracked = svc
            .ensure_worktree("svc", &repo, None, "dirty-untracked")
            .unwrap();
        fs::write(untracked.worktree_path.join("notes.txt"), "wip\n").unwrap();

        let pruned = svc.prune_clean_idle(0).unwrap();
        assert_eq!(pruned.len(), 1);
        assert_eq!(pruned[0].session_id, "0194f0a1-7b2c-7000-8000-112233445566");
        assert!(!clean.worktree_path.exists());
        assert!(ahead.worktree_path.is_dir());
        assert!(untracked.worktree_path.is_dir());
        assert_eq!(svc.list().unwrap().len(), 2);
    }
}
