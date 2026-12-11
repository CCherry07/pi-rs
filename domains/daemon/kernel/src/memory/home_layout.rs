use std::fs::OpenOptions;
use std::io::{ErrorKind, Write};
use std::path::{Component, Path, PathBuf};

use crate::storage::fs_guard::{ensure_private_dir_0700, user_home_dir};
use crate::{DaemonError, PrivateDaemonDir};

/// Strict UTF-8 byte cap applied to `<daemon_dir>/home/index.md` when injected on wakeup.
pub const MAX_INDEX_MD_PROMPT_BYTES: usize = 4_096;

const HOME_DIRNAME: &str = "home";
const NOTES_DIRNAME: &str = "notes";
const INSTRUCTIONS_FILENAME: &str = "instructions.md";
const INDEX_FILENAME: &str = "index.md";

const DEFAULT_INSTRUCTIONS_TEMPLATE: &str = "\
# Daemon Operating Instructions

You are a persistent Always-On assistant running with Lean Wakeup memory.

## Core Discipline
1. **Silent Run by default**: On background wakes (`TimerWake`, `Alert`), finish silently with no `outbox_send` call unless there is genuinely new, actionable information not already covered in the 48h Outbox ledger.
2. **Consult `index.md` before `notes/`**: Always check the injected `index.md` summary first, then use `read`, `grep`, `find`, or `ls` on `notes/*.md` for details instead of guessing.
3. **Maintain personal notes (`notes/` + `index.md`)**: Store durable environment facts, runbooks, and investigation conclusions in `notes/<topic>.md` (updating stale facts in place rather than appending logs), and keep `index.md` concise with one-line summaries pointing to each note.
4. **Save progress before sleeping**: Before scheduling a `follow_up` wake or ending an in-progress investigation, call `checkpoint_save` with a concise `summary` and optional `waiting_for` condition.
5. **Enter repositories explicitly**: Use `workspace_enter` (`read_only` for inspection, `isolated_worktree` for edits) before reading or modifying code inside a configured repository.
";

const DEFAULT_INDEX_TEMPLATE: &str = "\
# Personal Notes Index

<!-- Keep this file concise (under 4 KB): one line per note file in `notes/`. -->
<!-- Format: - [notes/topic.md]: One-line summary of what this note contains. -->
";

/// Classification of a candidate filesystem path relative to [`DaemonHomeMemory`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DaemonHomePathKind {
    /// `<daemon_dir>/home/instructions.md` (protected constitutional prompt prefix).
    Instructions,
    /// `<daemon_dir>/home/index.md`, `<daemon_dir>/home/notes`, or a non-escaping path inside `notes/`.
    PersonalNotes,
    /// Any other non-escaping path inside `<daemon_dir>/home/`.
    OtherHome,
    /// Outside `<daemon_dir>/home/` or escaping via symlink / traversal.
    Outside,
}

/// Manages `<agent_dir>/daemon/home/{instructions.md, index.md, notes/}` with `0700`/`0600`
/// single-owner permissions, bounded UTF-8 index loading, and symlink-safe path classification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaemonHomeMemory {
    home_dir: PathBuf,
    canonical_home_dir: PathBuf,
}

impl DaemonHomeMemory {
    /// Ensures `<daemon_dir>/home/` and `<daemon_dir>/home/notes/` (`0700` on Unix) and default
    /// `instructions.md` and `index.md` (`0600` on Unix) exist, rejecting symlinks and never
    /// overwriting pre-existing user-edited files.
    pub fn open_and_initialize(daemon_dir: &PrivateDaemonDir) -> Result<Self, DaemonError> {
        Self::open_and_initialize_dir(daemon_dir.path())
    }

    /// Ensures `<daemon_dir>`, `<daemon_dir>/home/`, and `<daemon_dir>/home/notes/` (`0700` on Unix)
    /// and default `instructions.md` and `index.md` (`0600` on Unix) exist without acquiring
    /// `daemon.lock` (for callers running inside a process that already holds [`PrivateDaemonDir`]).
    pub fn open_and_initialize_dir(daemon_dir: &Path) -> Result<Self, DaemonError> {
        ensure_private_dir_0700(daemon_dir, "daemon")?;
        let home_dir = daemon_dir.join(HOME_DIRNAME);
        ensure_private_dir_0700(&home_dir, "daemon home")?;

        let notes_dir = home_dir.join(NOTES_DIRNAME);
        ensure_private_dir_0700(&notes_dir, "daemon home notes")?;

        let instructions_path = home_dir.join(INSTRUCTIONS_FILENAME);
        ensure_default_private_file(
            &instructions_path,
            "daemon home instructions.md",
            DEFAULT_INSTRUCTIONS_TEMPLATE,
        )?;

        let index_path = home_dir.join(INDEX_FILENAME);
        ensure_default_private_file(&index_path, "daemon home index.md", DEFAULT_INDEX_TEMPLATE)?;

        let canonical_home_dir = std::fs::canonicalize(&home_dir)?;

        Ok(Self {
            home_dir,
            canonical_home_dir,
        })
    }

    pub fn home_dir(&self) -> &Path {
        &self.home_dir
    }

    pub fn instructions_path(&self) -> PathBuf {
        self.home_dir.join(INSTRUCTIONS_FILENAME)
    }

    pub fn index_path(&self) -> PathBuf {
        self.home_dir.join(INDEX_FILENAME)
    }

    pub fn notes_dir(&self) -> PathBuf {
        self.home_dir.join(NOTES_DIRNAME)
    }

    /// Reads `<home>/instructions.md` when present and non-empty, rejecting symlinks and non-files.
    pub fn read_instructions_prefix(&self) -> Result<Option<String>, DaemonError> {
        ensure_non_symlink_dir(&self.home_dir, "daemon home")?;
        let path = self.instructions_path();
        let Some(raw) = read_verified_regular_file(&path, "daemon home instructions.md")? else {
            return Ok(None);
        };
        let trimmed = raw.strip_prefix('\u{feff}').unwrap_or(&raw).trim();
        if trimmed.is_empty() {
            Ok(None)
        } else {
            Ok(Some(trimmed.to_owned()))
        }
    }

    /// Renders `<home>/index.md` for wakeup prompt injection, truncating safely at UTF-8 character
    /// boundaries around [`MAX_INDEX_MD_PROMPT_BYTES`] and attaching `notes/` path guidance.
    pub fn render_wakeup_index_section(&self) -> Result<String, DaemonError> {
        ensure_non_symlink_dir(&self.home_dir, "daemon home")?;
        let index_path = self.index_path();
        let notes_dir = self.notes_dir();
        let raw =
            read_verified_regular_file(&index_path, "daemon home index.md")?.unwrap_or_default();
        let body = raw.strip_prefix('\u{feff}').unwrap_or(&raw);

        if body.trim().is_empty() {
            return Ok(format!(
                "## Memory Index ({})\n\
                 (index.md is empty)\n\n\
                 Notes directory: `{}` — use `read`, `grep`, `find`, or `ls` on files here instead of guessing from memory.",
                index_path.display(),
                notes_dir.display(),
            ));
        }

        let total_bytes = body.len();
        let truncated = total_bytes > MAX_INDEX_MD_PROMPT_BYTES;
        let shown = if truncated {
            super::truncate_utf8_at_char_boundary(body, MAX_INDEX_MD_PROMPT_BYTES).trim_end()
        } else {
            body.trim()
        };

        let mut rendered = format!(
            "## Memory Index ({})\n\
             Consult this index first, then use `read`, `grep`, `find`, or `ls` inside `{}` for full topic notes instead of guessing.\n\n\
             {}",
            index_path.display(),
            notes_dir.display(),
            shown,
        );
        if truncated {
            rendered.push_str(&format!(
                "\n\n[index.md truncated at {MAX_INDEX_MD_PROMPT_BYTES} UTF-8 bytes ({total_bytes} bytes total); keep index.md concise with one-line summaries pointing to notes/]"
            ));
        }
        Ok(rendered)
    }

    /// Classifies `raw_path` (supporting `~`/`~/...`, relative paths against `base_cwd`, lexical `..`,
    /// and symlink/ancestor canonicalization) relative to this `DaemonHomeMemory`.
    pub fn classify_candidate_path(&self, base_cwd: &Path, raw_path: &str) -> DaemonHomePathKind {
        self.classify_candidate_path_with_home(base_cwd, raw_path, user_home_dir().as_deref())
    }

    /// Classifies a tool or shell path candidate, normalizing `@` prefixes, `file://` URIs,
    /// `$HOME`/`${HOME}` expansions, and Unicode space separators before [`Self::classify_candidate_path`].
    pub fn classify_tool_path(&self, base_cwd: &Path, raw_path: &str) -> DaemonHomePathKind {
        let home = user_home_dir();
        let cleaned = normalize_tool_or_shell_path(raw_path, home.as_deref());
        let Some(cleaned) = cleaned else {
            return DaemonHomePathKind::Outside;
        };
        self.classify_candidate_path_with_home(base_cwd, &cleaned, home.as_deref())
    }

    /// Resolves `raw_path` to its normalized/physical target path using the same rules as
    /// [`Self::classify_tool_path`] (used e.g. for enforcing `0600` after a permitted write).
    pub fn resolve_tool_physical_path(&self, base_cwd: &Path, raw_path: &str) -> Option<PathBuf> {
        let home = user_home_dir();
        let cleaned = normalize_tool_or_shell_path(raw_path, home.as_deref())?;
        resolve_physical_path(base_cwd, &cleaned, home.as_deref())
    }

    pub(crate) fn classify_candidate_path_with_home(
        &self,
        base_cwd: &Path,
        raw_path: &str,
        home_dir: Option<&Path>,
    ) -> DaemonHomePathKind {
        let Some(resolved) = resolve_physical_path(base_cwd, raw_path, home_dir) else {
            return DaemonHomePathKind::Outside;
        };

        let canonical_home = &self.canonical_home_dir;
        if !resolved.starts_with(canonical_home) {
            return DaemonHomePathKind::Outside;
        }

        let canonical_instructions = canonical_home.join(INSTRUCTIONS_FILENAME);
        if resolved == canonical_instructions || resolved.starts_with(&canonical_instructions) {
            return DaemonHomePathKind::Instructions;
        }

        let canonical_index = canonical_home.join(INDEX_FILENAME);
        let canonical_notes = canonical_home.join(NOTES_DIRNAME);
        if resolved == canonical_index
            || resolved.starts_with(&canonical_index)
            || resolved == canonical_notes
            || resolved.starts_with(&canonical_notes)
        {
            return DaemonHomePathKind::PersonalNotes;
        }

        DaemonHomePathKind::OtherHome
    }
}

fn ensure_default_private_file(
    path: &Path,
    label: &str,
    default_contents: &str,
) -> Result<(), DaemonError> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => validate_existing_private_file_meta(path, &meta, label),
        Err(err) if err.kind() == ErrorKind::NotFound => {
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            match options.open(path) {
                Ok(mut file) => {
                    file.write_all(default_contents.as_bytes())?;
                    file.flush()?;
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        let mode = file.metadata()?.permissions().mode() & 0o777;
                        if mode != 0o600 {
                            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
                        }
                    }
                    Ok(())
                }
                Err(err) if err.kind() == ErrorKind::AlreadyExists => {
                    let meta = std::fs::symlink_metadata(path)?;
                    validate_existing_private_file_meta(path, &meta, label)
                }
                Err(err) => Err(DaemonError::Io(err)),
            }
        }
        Err(err) => Err(DaemonError::Io(err)),
    }
}

fn validate_existing_private_file_meta(
    path: &Path,
    meta: &std::fs::Metadata,
    label: &str,
) -> Result<(), DaemonError> {
    if meta.file_type().is_symlink() {
        return Err(DaemonError::InsecurePath(format!(
            "{label} {} must not be a symlink",
            path.display()
        )));
    }
    if !meta.is_file() {
        return Err(DaemonError::InsecurePath(format!(
            "{label} {} is not a regular file",
            path.display()
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = meta.permissions().mode() & 0o777;
        if (mode & 0o022) != 0 {
            return Err(DaemonError::InsecurePath(format!(
                "{label} {} has group/world-writable permissions ({mode:04o})",
                path.display()
            )));
        }
        if mode != 0o600 {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        }
    }
    Ok(())
}

fn ensure_non_symlink_dir(path: &Path, label: &str) -> Result<(), DaemonError> {
    let meta = std::fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        return Err(DaemonError::InsecurePath(format!(
            "{label} directory {} must not be a symlink",
            path.display()
        )));
    }
    if !meta.is_dir() {
        return Err(DaemonError::InsecurePath(format!(
            "{label} path {} is not a directory",
            path.display()
        )));
    }
    Ok(())
}

fn read_verified_regular_file(path: &Path, label: &str) -> Result<Option<String>, DaemonError> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(DaemonError::Io(err)),
    };
    if meta.file_type().is_symlink() {
        return Err(DaemonError::InsecurePath(format!(
            "{label} {} must not be a symlink",
            path.display()
        )));
    }
    if !meta.is_file() {
        return Err(DaemonError::InsecurePath(format!(
            "{label} {} is not a regular file",
            path.display()
        )));
    }
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(DaemonError::Io(err)),
    }
}

fn resolve_physical_path(
    base_cwd: &Path,
    raw_path: &str,
    home_dir: Option<&Path>,
) -> Option<PathBuf> {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return None;
    }

    let expanded = if trimmed == "~" {
        home_dir?.to_path_buf()
    } else if let Some(rest) = trimmed.strip_prefix("~/").or_else(|| {
        if cfg!(windows) {
            trimmed.strip_prefix("~\\")
        } else {
            None
        }
    }) {
        home_dir?.join(rest)
    } else {
        PathBuf::from(trimmed)
    };

    let joined = if expanded.is_absolute() {
        expanded
    } else {
        let abs_cwd = if base_cwd.is_absolute() {
            base_cwd.to_path_buf()
        } else {
            std::env::current_dir().ok()?.join(base_cwd)
        };
        abs_cwd.join(expanded)
    };

    let mut resolved = PathBuf::new();
    for component in joined.components() {
        match component {
            Component::Prefix(prefix) => resolved.push(prefix.as_os_str()),
            Component::RootDir => resolved.push(Component::RootDir.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if resolved.parent().is_some() {
                    let _ = resolved.pop();
                }
            }
            Component::Normal(segment) => {
                resolved.push(segment);
                match std::fs::symlink_metadata(&resolved) {
                    Ok(meta) => {
                        if meta.file_type().is_symlink() {
                            // Fail closed on dangling/unresolvable symlinks.
                            resolved = std::fs::canonicalize(&resolved).ok()?;
                        } else if meta.is_dir()
                            && let Ok(canon) = std::fs::canonicalize(&resolved)
                        {
                            resolved = canon;
                        }
                    }
                    Err(err) if err.kind() == ErrorKind::NotFound => {}
                    Err(_) => return None,
                }
            }
        }
    }

    if let Ok(canon) = std::fs::canonicalize(&resolved) {
        resolved = canon;
    }

    Some(resolved)
}

fn normalize_tool_or_shell_path(raw: &str, home_dir: Option<&Path>) -> Option<String> {
    let normalized_spaces: String = raw
        .trim()
        .trim_matches(['\'', '"'])
        .chars()
        .map(|ch| {
            if matches!(
                ch,
                '\u{00a0}' | '\u{2000}'..='\u{200a}' | '\u{202f}' | '\u{205f}' | '\u{3000}'
            ) {
                ' '
            } else {
                ch
            }
        })
        .collect();
    let mut s = normalized_spaces.trim();
    if let Some(rest) = s.strip_prefix('@') {
        s = rest.trim();
    }
    if let Some(rest) = s
        .strip_prefix("file://localhost")
        .or_else(|| s.strip_prefix("file://"))
    {
        s = rest;
    }
    if s.is_empty() || s.contains('\0') {
        return None;
    }
    if s == "$HOME" || s == "${HOME}" {
        return Some(home_dir?.to_string_lossy().into_owned());
    }
    if let Some(rest) = s
        .strip_prefix("$HOME/")
        .or_else(|| s.strip_prefix("${HOME}/"))
    {
        return Some(home_dir?.join(rest).to_string_lossy().into_owned());
    }
    Some(s.to_owned())
}
