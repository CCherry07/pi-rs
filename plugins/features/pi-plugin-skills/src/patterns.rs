use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};

/// Returns `true` for `+`, `-`, or `!` override patterns used in `settings.skills`.
pub fn is_override_pattern(entry: &str) -> bool {
    entry.starts_with('!') || entry.starts_with('+') || entry.starts_with('-')
}

/// Returns `true` if `entry` contains glob wildcards (`*` or `?`).
pub fn has_glob_pattern(entry: &str) -> bool {
    entry.contains('*') || entry.contains('?')
}

/// Returns `true` if `entry` is either an override pattern or a glob pattern.
pub fn is_pattern(entry: &str) -> bool {
    is_override_pattern(entry) || has_glob_pattern(entry)
}

/// Splits raw `settings.skills` entries into plain paths and filter patterns.
pub fn split_patterns(entries: &[String]) -> (Vec<String>, Vec<String>) {
    let mut plain = Vec::new();
    let mut patterns = Vec::new();
    for entry in entries {
        if is_pattern(entry) {
            patterns.push(entry.clone());
        } else {
            plain.push(entry.clone());
        }
    }
    (plain, patterns)
}

/// Lexically normalizes `.` and `..` path segments without touching the filesystem or resolving symlinks.
pub(crate) fn normalize_lexical(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(
                    normalized.components().next_back(),
                    Some(Component::Normal(_))
                ) {
                    normalized.pop();
                } else if !matches!(
                    normalized.components().next_back(),
                    Some(Component::RootDir | Component::Prefix(_))
                ) {
                    normalized.push(component.as_os_str());
                }
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    if normalized.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        normalized
    }
}

pub(crate) fn is_enabled_by_overrides(path: &Path, patterns: &[String], base: &Path) -> bool {
    if patterns.is_empty() {
        return true;
    }
    let excludes: Vec<&str> = patterns
        .iter()
        .filter_map(|pattern| pattern.strip_prefix('!'))
        .collect();
    let force_includes: Vec<&str> = patterns
        .iter()
        .filter_map(|pattern| pattern.strip_prefix('+'))
        .collect();
    let force_excludes: Vec<&str> = patterns
        .iter()
        .filter_map(|pattern| pattern.strip_prefix('-'))
        .collect();

    let mut enabled = excludes.is_empty() || !matches_any_pattern(path, &excludes, base);
    if !force_includes.is_empty() && matches_any_exact_pattern(path, &force_includes, base) {
        enabled = true;
    }
    if !force_excludes.is_empty() && matches_any_exact_pattern(path, &force_excludes, base) {
        enabled = false;
    }
    enabled
}

pub(crate) fn is_enabled_by_patterns(path: &Path, patterns: &[String], base: &Path) -> bool {
    if patterns.is_empty() {
        return true;
    }
    let mut includes = Vec::new();
    let mut excludes = Vec::new();
    let mut force_includes = Vec::new();
    let mut force_excludes = Vec::new();
    for pattern in patterns {
        if let Some(rest) = pattern.strip_prefix('+') {
            force_includes.push(rest);
        } else if let Some(rest) = pattern.strip_prefix('-') {
            force_excludes.push(rest);
        } else if let Some(rest) = pattern.strip_prefix('!') {
            excludes.push(rest);
        } else {
            includes.push(pattern.as_str());
        }
    }

    let mut enabled = includes.is_empty() || matches_any_pattern(path, &includes, base);
    if enabled && !excludes.is_empty() && matches_any_pattern(path, &excludes, base) {
        enabled = false;
    }
    if !force_includes.is_empty() && matches_any_exact_pattern(path, &force_includes, base) {
        enabled = true;
    }
    if !force_excludes.is_empty() && matches_any_exact_pattern(path, &force_excludes, base) {
        enabled = false;
    }
    enabled
}

fn matches_any_pattern(path: &Path, patterns: &[&str], base: &Path) -> bool {
    let normalized_path = normalize_lexical(path);
    let normalized_base = normalize_lexical(base);
    let relative = relative_posix(&normalized_path, &normalized_base).filter(|rel| !rel.is_empty());
    let name = normalized_path
        .file_name()
        .and_then(OsStr::to_str)
        .unwrap_or_default();
    let absolute = posix_path(&normalized_path);

    let skill_parent = (name == "SKILL.md")
        .then(|| normalized_path.parent())
        .flatten();
    let parent_relative = skill_parent
        .and_then(|parent| relative_posix(parent, &normalized_base))
        .filter(|rel| !rel.is_empty());
    let parent_name = skill_parent
        .and_then(Path::file_name)
        .and_then(OsStr::to_str)
        .filter(|value| !value.is_empty());
    let parent_absolute = skill_parent.map(posix_path);

    patterns.iter().any(|pattern| {
        let normalized_pattern = normalize_pattern(pattern);
        relative
            .as_deref()
            .is_some_and(|rel| glob_matches(rel, &normalized_pattern))
            || (!name.is_empty() && glob_matches(name, &normalized_pattern))
            || glob_matches(&absolute, &normalized_pattern)
            || parent_relative
                .as_deref()
                .is_some_and(|rel| glob_matches(rel, &normalized_pattern))
            || parent_name.is_some_and(|parent| glob_matches(parent, &normalized_pattern))
            || parent_absolute
                .as_deref()
                .is_some_and(|parent| glob_matches(parent, &normalized_pattern))
    })
}

fn matches_any_exact_pattern(path: &Path, patterns: &[&str], base: &Path) -> bool {
    let normalized_path = normalize_lexical(path);
    let normalized_base = normalize_lexical(base);
    let relative = relative_posix(&normalized_path, &normalized_base).filter(|rel| !rel.is_empty());
    let name = normalized_path
        .file_name()
        .and_then(OsStr::to_str)
        .unwrap_or_default();
    let absolute = posix_path(&normalized_path);

    let skill_parent = (name == "SKILL.md")
        .then(|| normalized_path.parent())
        .flatten();
    let parent_relative = skill_parent
        .and_then(|parent| relative_posix(parent, &normalized_base))
        .filter(|rel| !rel.is_empty());
    let parent_absolute = skill_parent.map(posix_path);

    patterns.iter().any(|pattern| {
        let normalized = normalize_exact_pattern(pattern);
        relative.as_deref() == Some(normalized.as_str())
            || normalized == absolute
            || parent_relative.as_deref() == Some(normalized.as_str())
            || parent_absolute.as_deref() == Some(normalized.as_str())
    })
}

fn normalize_pattern(pattern: &str) -> String {
    pattern
        .strip_prefix("./")
        .or_else(|| pattern.strip_prefix(".\\"))
        .unwrap_or(pattern)
        .replace('\\', "/")
}

fn normalize_exact_pattern(pattern: &str) -> String {
    let stripped = pattern
        .strip_prefix("./")
        .or_else(|| pattern.strip_prefix(".\\"))
        .unwrap_or(pattern)
        .replace('\\', "/");
    posix_path(&normalize_lexical(Path::new(&stripped)))
}

fn posix_path(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn relative_posix(path: &Path, base: &Path) -> Option<String> {
    let path_components: Vec<Component<'_>> = path.components().collect();
    let base_components: Vec<Component<'_>> = base.components().collect();

    if path_components.first() != base_components.first() {
        return None;
    }

    let mut common = 0;
    while common < path_components.len()
        && common < base_components.len()
        && path_components[common] == base_components[common]
    {
        common += 1;
    }

    let mut parts = Vec::new();
    for _ in common..base_components.len() {
        parts.push("..".to_string());
    }
    for component in &path_components[common..] {
        if let Component::Normal(segment) = component {
            parts.push(segment.to_string_lossy().into_owned());
        }
    }
    Some(parts.join("/"))
}

fn glob_matches(value: &str, pattern: &str) -> bool {
    if value.is_empty() && pattern.is_empty() {
        return true;
    }
    let val_segs: Vec<&str> = value.split('/').collect();
    let pat_segs: Vec<&str> = pattern.split('/').collect();
    let mut memo = vec![vec![None; val_segs.len() + 1]; pat_segs.len() + 1];
    match_segments(&pat_segs, &val_segs, 0, 0, &mut memo)
}

fn match_segments(
    pat_segs: &[&str],
    val_segs: &[&str],
    pi: usize,
    vi: usize,
    memo: &mut [Vec<Option<bool>>],
) -> bool {
    if let Some(cached) = memo[pi][vi] {
        return cached;
    }
    let matched = if pi == pat_segs.len() && vi == val_segs.len() {
        true
    } else if pi == pat_segs.len() {
        false
    } else if pat_segs[pi] == "**" {
        match_segments(pat_segs, val_segs, pi + 1, vi, memo)
            || (vi < val_segs.len()
                && !val_segs[vi].starts_with('.')
                && match_segments(pat_segs, val_segs, pi, vi + 1, memo))
    } else if vi == val_segs.len() {
        false
    } else {
        segment_matches(val_segs[vi], pat_segs[pi])
            && match_segments(pat_segs, val_segs, pi + 1, vi + 1, memo)
    };
    memo[pi][vi] = Some(matched);
    matched
}

fn segment_matches(value: &str, pattern: &str) -> bool {
    if value.starts_with('.') && !pattern.starts_with('.') {
        return false;
    }
    let v: Vec<char> = value.chars().collect();
    let p: Vec<char> = pattern.chars().collect();
    let (mut vi, mut pi) = (0, 0);
    let mut star_pi = None;
    let mut star_vi = 0;

    while vi < v.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == v[vi]) {
            vi += 1;
            pi += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            star_vi = vi;
            pi += 1;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_vi += 1;
            vi = star_vi;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn override_and_glob_patterns_match_skill_md_and_parent_directory() {
        let base = Path::new("/project/.pi");
        let calendar = Path::new("/project/.pi/skills/calendar/SKILL.md");
        let deploy = Path::new("/project/.pi/skills/deploy/SKILL.md");

        assert!(!is_enabled_by_overrides(
            calendar,
            &["-skills/calendar".into()],
            base
        ));
        assert!(is_enabled_by_overrides(
            deploy,
            &["-skills/calendar".into()],
            base
        ));
        assert!(!is_enabled_by_overrides(
            calendar,
            &["!calendar".into()],
            base
        ));
        assert!(is_enabled_by_overrides(
            calendar,
            &["!skills/*".into(), "+skills/calendar".into()],
            base
        ));
        assert!(!is_enabled_by_overrides(
            calendar,
            &["+skills/calendar".into(), "-skills/calendar".into()],
            base
        ));
        assert!(is_enabled_by_patterns(
            calendar,
            &["skills/cal*".into()],
            base
        ));
        assert!(!is_enabled_by_patterns(
            deploy,
            &["skills/cal*".into()],
            base
        ));
    }
}
