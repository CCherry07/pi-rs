use std::path::{Path, PathBuf};

/// Normalizes existing paths and gives not-yet-created session files a stable
/// identity by canonicalizing their nearest existing parent.
pub fn comparable_path(path: &Path) -> PathBuf {
    if let Ok(canonical) = std::fs::canonicalize(path) {
        return canonical;
    }
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    match (absolute.parent(), absolute.file_name()) {
        (Some(parent), Some(file_name)) => std::fs::canonicalize(parent)
            .map(|parent| parent.join(file_name))
            .unwrap_or(absolute),
        _ => absolute,
    }
}

pub fn isolated_session_directory(owner: &Path) -> PathBuf {
    let stem = owner
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("session");
    owner
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(stem)
        .join("isolated")
}

pub fn isolated_session_path(owner: &Path, child_session_id: &str) -> PathBuf {
    isolated_session_directory(owner).join(format!("{child_session_id}.jsonl"))
}

pub(crate) fn sibling_session_path(current: &Path, session_id: &str) -> PathBuf {
    let filename = format!("{session_id}.jsonl");
    match current.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(filename),
        _ => PathBuf::from(filename),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn comparable_path_canonicalizes_the_parent_of_a_missing_file() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("missing.jsonl");

        assert_eq!(
            comparable_path(&path),
            directory
                .path()
                .canonicalize()
                .unwrap()
                .join("missing.jsonl")
        );
    }
}
