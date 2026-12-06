//! Shared domain value objects and errors used across Hermes storage, indexing,
//! and provider modules. Pure data, zero I/O.

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::core_memory::standing::StandingError;

#[derive(Debug, Error)]
pub(crate) enum StoreError {
    #[error("memory operation aborted")]
    Aborted,
    #[error("invalid memory target {0}; use memory, user, project, or failure")]
    InvalidTarget(String),
    #[error("Project memory is not available (no project detected).")]
    ProjectUnavailable,
    #[error("memory storage error: {0}")]
    Io(#[from] std::io::Error),
    #[error("memory index error: {0}")]
    Database(#[from] rusqlite::Error),
    #[error("standing instruction error: {0}")]
    Standing(#[from] StandingError),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum MemoryTarget {
    Memory,
    User,
    Project,
    Failure,
}

impl MemoryTarget {
    pub(crate) const ALL: [Self; 4] = [Self::Memory, Self::User, Self::Failure, Self::Project];

    pub(crate) fn parse(value: &str) -> Result<Self, StoreError> {
        match value {
            "memory" => Ok(Self::Memory),
            "user" => Ok(Self::User),
            "project" => Ok(Self::Project),
            "failure" => Ok(Self::Failure),
            other => Err(StoreError::InvalidTarget(other.to_string())),
        }
    }

    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Memory => "memory",
            Self::User => "user",
            Self::Project => "project",
            Self::Failure => "failure",
        }
    }

    pub(crate) const fn index_target(self) -> &'static str {
        match self {
            Self::Project => "memory",
            other => other.as_str(),
        }
    }

    pub(crate) fn from_index_target(value: &str, project: bool) -> Option<Self> {
        match (value, project) {
            ("memory", true) => Some(Self::Project),
            ("memory", false) => Some(Self::Memory),
            ("user", _) => Some(Self::User),
            ("failure", _) => Some(Self::Failure),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum MemoryCategory {
    Failure,
    Correction,
    Insight,
    Preference,
    Convention,
    ToolQuirk,
}

impl MemoryCategory {
    pub(crate) fn parse(value: &str) -> Option<Self> {
        match value {
            "failure" => Some(Self::Failure),
            "correction" => Some(Self::Correction),
            "insight" => Some(Self::Insight),
            "preference" => Some(Self::Preference),
            "convention" => Some(Self::Convention),
            "tool-quirk" => Some(Self::ToolQuirk),
            _ => None,
        }
    }

    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Failure => "failure",
            Self::Correction => "correction",
            Self::Insight => "insight",
            Self::Preference => "preference",
            Self::Convention => "convention",
            Self::ToolQuirk => "tool-quirk",
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct MemoryIndexRecord {
    pub(crate) project: Option<String>,
    pub(crate) target: MemoryTarget,
    pub(crate) category: Option<MemoryCategory>,
    pub(crate) content: String,
    pub(crate) failure_reason: Option<String>,
    pub(crate) tool_state: Option<String>,
    pub(crate) corrected_to: Option<String>,
    pub(crate) created: String,
    pub(crate) last_referenced: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct MarkdownSyncResult {
    pub(crate) files_scanned: usize,
    pub(crate) entries_scanned: usize,
    pub(crate) imported: usize,
    pub(crate) skipped: usize,
    pub(crate) removed: usize,
    pub(crate) project_count: usize,
    pub(crate) warnings: Vec<String>,
}

/// Resolve every existing symbolic-link component while still returning a
/// stable target for a not-yet-created or dangling-link destination. Mutations
/// and locks use this identity so publishing Markdown or SQLite files never
/// replaces the link itself and aliases serialize on the same backing file.
pub(crate) fn canonical_storage_path(path: &Path) -> Result<PathBuf, std::io::Error> {
    const MAX_SYMLINK_DEPTH: usize = 40;

    let mut pending = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    for _ in 0..=MAX_SYMLINK_DEPTH {
        let (mut current, parts) = split_absolute_path(&pending);
        let mut restarted = false;
        for (index, part) in parts.iter().enumerate() {
            if part == ".." {
                current.pop();
                continue;
            }
            if part == "." {
                continue;
            }
            let candidate = current.join(part);
            match fs::symlink_metadata(&candidate) {
                Ok(metadata) if metadata.file_type().is_symlink() => {
                    let target = fs::read_link(&candidate)?;
                    pending = if target.is_absolute() {
                        target
                    } else {
                        current.join(target)
                    };
                    for remainder in &parts[index + 1..] {
                        pending.push(remainder);
                    }
                    restarted = true;
                    break;
                }
                Ok(_) => current = candidate,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    current = fs::canonicalize(&current).unwrap_or(current);
                    current.push(part);
                    for remainder in &parts[index + 1..] {
                        current.push(remainder);
                    }
                    return Ok(current);
                }
                Err(error) => return Err(error),
            }
        }
        if !restarted {
            return fs::canonicalize(&current).or(Ok(current));
        }
    }

    Err(std::io::Error::other(format!(
        "Symbolic link loop detected while resolving {}",
        path.display()
    )))
}

fn split_absolute_path(path: &Path) -> (PathBuf, Vec<OsString>) {
    let mut root = PathBuf::new();
    let mut parts = Vec::new();
    for component in path.components() {
        match component {
            std::path::Component::Prefix(prefix) => root.push(prefix.as_os_str()),
            std::path::Component::RootDir => root.push(std::path::MAIN_SEPARATOR_STR),
            std::path::Component::CurDir => parts.push(OsString::from(".")),
            std::path::Component::ParentDir => parts.push(OsString::from("..")),
            std::path::Component::Normal(part) => parts.push(part.to_os_string()),
        }
    }
    (root, parts)
}
