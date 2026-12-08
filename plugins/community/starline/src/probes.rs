//! Non-blocking background probes (Git working-tree status and project runtime toolchain).
//!
//! All subprocess work runs on Tokio background tasks with strict debounce and in-flight
//! coalescing so the Ratatui render loop never blocks on filesystem or git I/O.

use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

const GIT_DEBOUNCE: Duration = Duration::from_secs(2);
const RUNTIME_CACHE_TTL: Duration = Duration::from_secs(60);
const MAX_CHANGED_FILES: usize = 30;

/// One changed file entry reported by `git status --porcelain=v2`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitFileChange {
    pub status: String,
    pub path: String,
}

/// Snapshot of read-only Git repository status for the current working directory.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GitProbeSnapshot {
    pub cwd: String,
    pub branch: Option<String>,
    pub ahead: u32,
    pub behind: u32,
    pub staged: u32,
    pub modified: u32,
    pub untracked: u32,
    pub conflicted: u32,
    pub stashes: u32,
    pub changed_files: Vec<GitFileChange>,
}

impl GitProbeSnapshot {
    pub fn dirty_count(&self) -> u32 {
        self.staged
            .saturating_add(self.modified)
            .saturating_add(self.untracked)
            .saturating_add(self.conflicted)
    }

    pub fn is_clean(&self) -> bool {
        self.dirty_count() == 0
    }
}

/// Detected primary runtime / toolchain for the current workspace directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeProbeSnapshot {
    pub cwd: String,
    pub kind: &'static str,
    pub version: Option<String>,
}

#[derive(Debug, Default)]
struct ProbeStore {
    git: Option<GitProbeSnapshot>,
    git_last_cwd: String,
    git_last_started: Option<Instant>,
    runtime: Option<RuntimeProbeSnapshot>,
    runtime_last_cwd: String,
    runtime_last_started: Option<Instant>,
}

/// Thread-safe coordinator for debounced background probes.
#[derive(Debug, Default)]
pub struct ProbeManager {
    state: RwLock<ProbeStore>,
    git_in_flight: AtomicBool,
    runtime_in_flight: AtomicBool,
    revision: AtomicU64,
}

impl ProbeManager {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::Relaxed)
    }

    pub fn git_snapshot(&self) -> Option<GitProbeSnapshot> {
        self.state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .git
            .clone()
    }

    pub fn runtime_snapshot(&self) -> Option<RuntimeProbeSnapshot> {
        self.state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .runtime
            .clone()
    }

    /// Directly injects a Git snapshot (primarily for deterministic tests).
    #[cfg(all(test, feature = "ratatui"))]
    pub(crate) fn set_git_snapshot_for_test(&self, snapshot: Option<GitProbeSnapshot>) {
        let mut guard = self
            .state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(ref snap) = snapshot {
            guard.git_last_cwd = snap.cwd.clone();
            guard.git_last_started = Some(Instant::now());
        }
        guard.git = snapshot;
        self.revision.fetch_add(1, Ordering::Relaxed);
    }

    /// Directly injects a Runtime snapshot (primarily for deterministic tests).
    #[cfg(all(test, feature = "ratatui"))]
    pub(crate) fn set_runtime_snapshot_for_test(&self, snapshot: Option<RuntimeProbeSnapshot>) {
        let mut guard = self
            .state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(ref snap) = snapshot {
            guard.runtime_last_cwd = snap.cwd.clone();
            guard.runtime_last_started = Some(Instant::now());
        }
        guard.runtime = snapshot;
        self.revision.fetch_add(1, Ordering::Relaxed);
    }

    /// Triggers a non-blocking Git probe if debounced cooldown expired or `cwd` changed.
    pub fn maybe_refresh_git(self: &Arc<Self>, cwd: &str, force: bool) {
        if cwd.trim().is_empty() {
            return;
        }
        let now = Instant::now();
        {
            let mut guard = self
                .state
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let cwd_changed = guard.git_last_cwd != cwd;
            let stale = guard
                .git_last_started
                .is_none_or(|t| now.saturating_duration_since(t) >= GIT_DEBOUNCE);
            if !force && !cwd_changed && !stale {
                return;
            }
            if self
                .git_in_flight
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                return;
            }
            guard.git_last_cwd = cwd.to_string();
            guard.git_last_started = Some(now);
        }

        let manager = Arc::clone(self);
        let cwd_owned = cwd.to_string();
        let spawn_result = std::thread::Builder::new()
            .name("starline-git-probe".into())
            .spawn(move || {
                let result = probe_git_sync(&cwd_owned);
                {
                    let mut guard = manager
                        .state
                        .write()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if guard.git_last_cwd == cwd_owned {
                        guard.git = result;
                        manager.revision.fetch_add(1, Ordering::Relaxed);
                    }
                }
                manager.git_in_flight.store(false, Ordering::Release);
            });
        if spawn_result.is_err() {
            self.git_in_flight.store(false, Ordering::Release);
        }
    }

    /// Triggers a non-blocking project runtime probe if cache expired or `cwd` changed.
    pub fn maybe_refresh_runtime(self: &Arc<Self>, cwd: &str) {
        if cwd.trim().is_empty() {
            return;
        }
        let now = Instant::now();
        {
            let mut guard = self
                .state
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let cwd_changed = guard.runtime_last_cwd != cwd;
            let stale = guard
                .runtime_last_started
                .is_none_or(|t| now.saturating_duration_since(t) >= RUNTIME_CACHE_TTL);
            if !cwd_changed && !stale {
                return;
            }
            if self
                .runtime_in_flight
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                return;
            }
            guard.runtime_last_cwd = cwd.to_string();
            guard.runtime_last_started = Some(now);
        }

        let manager = Arc::clone(self);
        let cwd_owned = cwd.to_string();
        let spawn_result = std::thread::Builder::new()
            .name("starline-rt-probe".into())
            .spawn(move || {
                let result = probe_runtime_sync(&cwd_owned);
                {
                    let mut guard = manager
                        .state
                        .write()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if guard.runtime_last_cwd == cwd_owned {
                        guard.runtime = result;
                        manager.revision.fetch_add(1, Ordering::Relaxed);
                    }
                }
                manager.runtime_in_flight.store(false, Ordering::Release);
            });
        if spawn_result.is_err() {
            self.runtime_in_flight.store(false, Ordering::Release);
        }
    }
}

fn probe_git_sync(cwd: &str) -> Option<GitProbeSnapshot> {
    let status_out = std::process::Command::new("git")
        .args(["status", "--porcelain=v2", "--branch"])
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !status_out.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&status_out.stdout);
    let mut snapshot = parse_git_porcelain_v2(cwd, &stdout);

    if let Ok(stash_out) = std::process::Command::new("git")
        .args(["stash", "list"])
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        && stash_out.status.success()
    {
        let stash_stdout = String::from_utf8_lossy(&stash_out.stdout);
        snapshot.stashes = stash_stdout
            .lines()
            .filter(|line| !line.trim().is_empty())
            .count() as u32;
    }

    Some(snapshot)
}

/// Pure parser for `git status --porcelain=v2 --branch`.
pub fn parse_git_porcelain_v2(cwd: &str, stdout: &str) -> GitProbeSnapshot {
    let mut snap = GitProbeSnapshot {
        cwd: cwd.to_string(),
        ..GitProbeSnapshot::default()
    };

    for line in stdout.lines() {
        if let Some(rest) = line.strip_prefix("# branch.head ") {
            let branch = rest.trim();
            if !branch.is_empty() && branch != "(detached)" {
                snap.branch = Some(branch.to_string());
            }
        } else if let Some(rest) = line.strip_prefix("# branch.oid ") {
            let oid = rest.trim();
            if snap.branch.is_none() && oid.len() >= 7 && oid != "(initial)" {
                snap.branch = Some(oid[..7].to_string());
            }
        } else if let Some(rest) = line.strip_prefix("# branch.ab ") {
            for part in rest.split_whitespace() {
                if let Some(a) = part.strip_prefix('+') {
                    snap.ahead = a.parse().unwrap_or(0);
                } else if let Some(b) = part.strip_prefix('-') {
                    snap.behind = b.parse().unwrap_or(0);
                }
            }
        } else if let Some(rest) = line.strip_prefix("1 ") {
            // Ordinary changed entry: `1 <XY> <sub> <mH> <mI> <mW> <hH> <hI> <path>`
            let mut parts = rest.splitn(8, ' ');
            if let Some(xy) = parts.next() {
                let bytes = xy.as_bytes();
                let x = bytes.first().copied().unwrap_or(b'.');
                let y = bytes.get(1).copied().unwrap_or(b'.');
                if x != b'.' {
                    snap.staged = snap.staged.saturating_add(1);
                }
                if y != b'.' {
                    snap.modified = snap.modified.saturating_add(1);
                }
                if let Some(path) = parts.nth(6)
                    && snap.changed_files.len() < MAX_CHANGED_FILES
                {
                    snap.changed_files.push(GitFileChange {
                        status: xy.to_string(),
                        path: path.to_string(),
                    });
                }
            }
        } else if let Some(rest) = line.strip_prefix("2 ") {
            // Rename/copy entry: `2 <XY> <sub> <mH> <mI> <mW> <hH> <hI> <Xscore> <path>\t<origPath>`
            let mut parts = rest.splitn(9, ' ');
            if let Some(xy) = parts.next() {
                let bytes = xy.as_bytes();
                let x = bytes.first().copied().unwrap_or(b'.');
                let y = bytes.get(1).copied().unwrap_or(b'.');
                if x != b'.' {
                    snap.staged = snap.staged.saturating_add(1);
                }
                if y != b'.' {
                    snap.modified = snap.modified.saturating_add(1);
                }
                if let Some(paths) = parts.nth(7)
                    && snap.changed_files.len() < MAX_CHANGED_FILES
                {
                    let display = paths.split('\t').next().unwrap_or(paths);
                    snap.changed_files.push(GitFileChange {
                        status: xy.to_string(),
                        path: display.to_string(),
                    });
                }
            }
        } else if let Some(rest) = line.strip_prefix("u ") {
            // Unmerged / conflicted entry
            snap.conflicted = snap.conflicted.saturating_add(1);
            let mut parts = rest.splitn(10, ' ');
            if let Some(xy) = parts.next()
                && let Some(path) = parts.nth(8)
                && snap.changed_files.len() < MAX_CHANGED_FILES
            {
                snap.changed_files.push(GitFileChange {
                    status: xy.to_string(),
                    path: path.to_string(),
                });
            }
        } else if let Some(path) = line.strip_prefix("? ") {
            snap.untracked = snap.untracked.saturating_add(1);
            if snap.changed_files.len() < MAX_CHANGED_FILES {
                snap.changed_files.push(GitFileChange {
                    status: "??".to_string(),
                    path: path.to_string(),
                });
            }
        }
    }

    snap
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RuntimeMarker {
    pub(crate) kind: &'static str,
    pub(crate) command: &'static str,
    pub(crate) arg: &'static str,
}

/// Detects the primary workspace runtime marker from files present in `cwd` (no parent traversal).
pub(crate) fn detect_runtime_marker(cwd: &Path) -> Option<RuntimeMarker> {
    if cwd.join("Cargo.toml").is_file() {
        return Some(RuntimeMarker {
            kind: "rust",
            command: "rustc",
            arg: "--version",
        });
    }
    if cwd.join("bun.lock").is_file() || cwd.join("bun.lockb").is_file() {
        return Some(RuntimeMarker {
            kind: "bun",
            command: "bun",
            arg: "--version",
        });
    }
    if cwd.join("deno.json").is_file() || cwd.join("deno.jsonc").is_file() {
        return Some(RuntimeMarker {
            kind: "deno",
            command: "deno",
            arg: "--version",
        });
    }
    if cwd.join("package.json").is_file() {
        return Some(RuntimeMarker {
            kind: "node",
            command: "node",
            arg: "-v",
        });
    }
    if cwd.join("go.mod").is_file() {
        return Some(RuntimeMarker {
            kind: "go",
            command: "go",
            arg: "version",
        });
    }
    if cwd.join("pyproject.toml").is_file() || cwd.join("requirements.txt").is_file() {
        return Some(RuntimeMarker {
            kind: "python",
            command: "python3",
            arg: "--version",
        });
    }
    None
}

/// Extracts a concise `major.minor[.patch]` version token from CLI version output.
pub fn parse_runtime_version(raw: &str) -> Option<String> {
    let first_line = raw.lines().next()?.trim();
    for token in first_line.split_whitespace() {
        let cleaned = token
            .trim_start_matches('v')
            .trim_start_matches("go")
            .trim_end_matches(',');
        let mut parts = cleaned.split('.');
        let major = parts.next()?;
        let minor = parts.next();
        if !major.is_empty()
            && major.chars().all(|c| c.is_ascii_digit())
            && let Some(minor) = minor
            && !minor.is_empty()
            && minor.chars().take_while(|c| c.is_ascii_digit()).count() > 0
        {
            let minor_digits: String = minor.chars().take_while(|c| c.is_ascii_digit()).collect();
            let patch = parts
                .next()
                .map(|p| {
                    p.chars()
                        .take_while(|c| c.is_ascii_digit())
                        .collect::<String>()
                })
                .filter(|p| !p.is_empty());
            return Some(match patch {
                Some(patch) => format!("{major}.{minor_digits}.{patch}"),
                None => format!("{major}.{minor_digits}"),
            });
        }
    }
    None
}

fn probe_runtime_sync(cwd: &str) -> Option<RuntimeProbeSnapshot> {
    let path = Path::new(cwd);
    let marker = detect_runtime_marker(path)?;
    let version = std::process::Command::new(marker.command)
        .arg(marker.arg)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|out| out.status.success())
        .and_then(|out| parse_runtime_version(&String::from_utf8_lossy(&out.stdout)));
    Some(RuntimeProbeSnapshot {
        cwd: cwd.to_string(),
        kind: marker.kind,
        version,
    })
}
