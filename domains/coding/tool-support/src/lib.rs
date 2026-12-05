pub mod diff;
mod file_mutation;
pub mod presentation;
pub use diff::{
    ContextDiff, LineEditSpan, generate_context_diff, generate_diff_with_offsets,
    generate_windowed_line_diff,
};
pub use file_mutation::with_file_mutation_queue;
pub use pi_workspace::{
    CodingContextExt, WorkspaceSpec, standalone_tool_context, standalone_tool_context_in,
    workspace_environment,
};

use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use pi_core::{ToolExecutionMode, ToolSpec};
use pi_plugin::{ToolContext, ToolError};

/// Returns the Coding workspace execution directory from `context`, or an actionable execution error
/// if no Coding workspace is attached to the active [`pi_core::Environment`].
pub fn require_tool_cwd(context: &ToolContext) -> Result<PathBuf, ToolError> {
    context
        .require_cwd()
        .map_err(|error| execution(error.to_string()))
}
use serde_json::{Value, json, value::RawValue};
use unicode_normalization::UnicodeNormalization as _;

pub const MAX_OUTPUT_BYTES: usize = 1_000_000;
pub const MAX_OUTPUT_LINES: usize = 2000;
pub const MAX_WRITE_BYTES: usize = 10 * 1024 * 1024;

pub fn spec(name: &str, description: &str, parameters: Value) -> ToolSpec {
    let parameters = pi_core::json::parse_raw_value(
        &serde_json::to_vec(&parameters).expect("tool parameters are valid JSON"),
    )
    .expect("serialized tool parameters are valid JSON");
    ToolSpec {
        name: name.to_string(),
        label: name.to_string(),
        description: description.to_string(),
        parameters,
        output_schema: None,
        constrained_sampling: None,
        execution_mode: ToolExecutionMode::Parallel,
        prompt_snippet: None,
        prompt_guidelines: Vec::new(),
    }
}

pub fn with_prompt(
    mut tool: ToolSpec,
    snippet: impl Into<String>,
    guidelines: impl IntoIterator<Item = impl Into<String>>,
) -> ToolSpec {
    tool.prompt_snippet = Some(snippet.into());
    tool.prompt_guidelines = guidelines.into_iter().map(Into::into).collect();
    tool
}

/// Resolve a tool path with the same input semantics as Pi's `resolveToCwd`.
///
/// This deliberately does not confine the result to `cwd`: Pi's project trust
/// controls project resource loading, not filesystem tool access.
pub fn resolve_to_cwd(cwd: &Path, input: &str) -> Result<PathBuf, ToolError> {
    let candidate = normalize_tool_path_input(input)?;
    let cwd = absolute_lexical_path(cwd)?;
    let joined = if candidate.is_absolute() {
        candidate
    } else {
        cwd.join(candidate)
    };
    Ok(lexical_normalize(&joined))
}

/// Resolve a path for reading, including Pi's macOS filename fallbacks.
pub fn resolve_read_path(cwd: &Path, input: &str) -> Result<PathBuf, ToolError> {
    let resolved = resolve_to_cwd(cwd, input)?;
    if resolved.exists() {
        return Ok(resolved);
    }
    let Some(text) = resolved.to_str() else {
        return Ok(resolved);
    };

    let am_pm = macos_screenshot_path_variant(text);
    if am_pm != text && Path::new(&am_pm).exists() {
        return Ok(PathBuf::from(am_pm));
    }

    let nfd = text.nfd().collect::<String>();
    if nfd != text && Path::new(&nfd).exists() {
        return Ok(PathBuf::from(nfd));
    }

    let curly = text.replace('\'', "\u{2019}");
    if curly != text && Path::new(&curly).exists() {
        return Ok(PathBuf::from(curly));
    }

    let nfd_curly = nfd.replace('\'', "\u{2019}");
    if nfd_curly != text && Path::new(&nfd_curly).exists() {
        return Ok(PathBuf::from(nfd_curly));
    }

    Ok(resolved)
}

fn normalize_tool_path_input(input: &str) -> Result<PathBuf, ToolError> {
    let mut normalized = input
        .chars()
        .map(|character| {
            if matches!(
                character,
                '\u{00a0}' | '\u{2000}'..='\u{200a}' | '\u{202f}' | '\u{205f}' | '\u{3000}'
            ) {
                ' '
            } else {
                character
            }
        })
        .collect::<String>();
    if normalized.starts_with('@') {
        normalized.remove(0);
    }
    normalized = normalize_windows_shell_path(normalized);

    let is_tilde_child =
        normalized.starts_with("~/") || cfg!(windows) && normalized.starts_with("~\\");
    if normalized == "~" || is_tilde_child {
        let home = user_home_dir().ok_or_else(|| execution("cannot determine home directory"))?;
        if normalized == "~" {
            return Ok(home);
        }
        return Ok(home.join(&normalized[2..]));
    }

    if normalized.starts_with("file://") {
        let url = url::Url::parse(&normalized)
            .map_err(|error| invalid(format!("invalid file URL: {error}")))?;
        return url
            .to_file_path()
            .map_err(|()| invalid("file URL cannot be converted to a local path"));
    }

    Ok(PathBuf::from(normalized))
}

fn absolute_lexical_path(path: &Path) -> Result<PathBuf, ToolError> {
    if path.is_absolute() {
        return Ok(lexical_normalize(path));
    }
    let process_cwd = std::env::current_dir()
        .map_err(|error| execution(format!("cannot access process working directory: {error}")))?;
    Ok(lexical_normalize(&process_cwd.join(path)))
}

fn user_home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
        .or_else(windows_user_home_dir)
}

#[cfg(windows)]
fn windows_user_home_dir() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            let drive = std::env::var_os("HOMEDRIVE")?;
            let path = std::env::var_os("HOMEPATH")?;
            Some(PathBuf::from(drive).join(path))
        })
}

#[cfg(not(windows))]
fn windows_user_home_dir() -> Option<PathBuf> {
    None
}

#[cfg(windows)]
fn normalize_windows_shell_path(input: String) -> String {
    if !input.starts_with('/') || input.starts_with("//") || input.contains('\\') {
        return input;
    }
    let path = input
        .strip_prefix("/mnt/")
        .or_else(|| input.strip_prefix("/cygdrive/"))
        .or_else(|| input.strip_prefix('/'));
    let Some(path) = path else { return input };
    let mut characters = path.chars();
    let Some(drive) = characters.next().filter(char::is_ascii_alphabetic) else {
        return input;
    };
    let remainder = characters.as_str();
    if !remainder.is_empty() && !remainder.starts_with('/') {
        return input;
    }
    format!(
        "{}:\\{}",
        drive.to_ascii_uppercase(),
        remainder.trim_start_matches('/').replace('/', "\\")
    )
}

#[cfg(not(windows))]
fn normalize_windows_shell_path(input: String) -> String {
    input
}

fn macos_screenshot_path_variant(path: &str) -> String {
    ["AM", "Am", "aM", "am", "PM", "Pm", "pM", "pm"]
        .into_iter()
        .fold(path.to_string(), |path, marker| {
            path.replace(&format!(" {marker}."), &format!("\u{202f}{marker}."))
        })
}

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut output = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                output.pop();
            }
            component => output.push(component.as_os_str()),
        }
    }
    output
}

pub fn require_str<'a>(value: &'a Value, key: &str) -> Result<&'a str, ToolError> {
    value
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| invalid(format!("`{key}` must be a string")))
}

pub fn optional_positive_usize(
    value: &Value,
    key: &str,
    default: usize,
) -> Result<usize, ToolError> {
    match value.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(value) => {
            let number = value
                .as_u64()
                .and_then(|number| usize::try_from(number).ok())
                .ok_or_else(|| invalid(format!("`{key}` must be a positive integer")))?;
            if number == 0 {
                Err(invalid(format!("`{key}` must be greater than 0")))
            } else {
                Ok(number)
            }
        }
    }
}

/// Reads Pi's optional numeric arguments without imposing integer-only schema
/// constraints. Individual tools own their range and rounding semantics.
pub fn optional_number(value: &Value, key: &str) -> Result<Option<f64>, ToolError> {
    match value.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_f64()
            .filter(|number| number.is_finite())
            .map(Some)
            .ok_or_else(|| invalid(format!("`{key}` must be a finite number"))),
    }
}

/// Pi's search/list tools floor numeric limits and always return at least one
/// result when there is a match, including for zero or negative limits.
pub fn optional_result_limit(value: &Value, key: &str, default: usize) -> Result<usize, ToolError> {
    Ok(optional_number(value, key)?.map_or(default, |number| number.floor().max(1.0) as usize))
}

pub fn truncate_head(lines: impl IntoIterator<Item = String>, max_lines: usize) -> (String, bool) {
    let mut output = String::new();
    let mut truncated = false;
    for (index, line) in lines.into_iter().enumerate() {
        if index >= max_lines || output.len().saturating_add(line.len() + 1) > MAX_OUTPUT_BYTES {
            truncated = true;
            break;
        }
        if !output.is_empty() {
            output.push('\n');
        }
        output.push_str(&line);
    }
    (output, truncated)
}

pub fn truncate_tail(text: &str) -> (String, bool) {
    if text.len() <= MAX_OUTPUT_BYTES && text.lines().count() <= MAX_OUTPUT_LINES {
        return (text.to_string(), false);
    }
    let mut kept = Vec::new();
    let mut bytes = 0usize;
    for line in text.lines().rev() {
        if kept.len() >= MAX_OUTPUT_LINES || bytes.saturating_add(line.len() + 1) > MAX_OUTPUT_BYTES
        {
            break;
        }
        bytes += line.len() + 1;
        kept.push(line);
    }
    kept.reverse();
    (kept.join("\n"), true)
}

/// Limits complete rendered lines by byte length using Pi's tool-result shape.
///
/// A line that would cross the limit is excluded rather than split. When
/// truncation occurs, the returned details match Pi's `truncateHead` metadata.
pub fn truncate_lines_by_bytes(lines: &[String], maximum_bytes: usize) -> (String, Option<Value>) {
    let total_bytes = lines.iter().map(String::len).sum::<usize>() + lines.len().saturating_sub(1);
    if total_bytes <= maximum_bytes {
        return (lines.join("\n"), None);
    }

    let mut output = String::new();
    let mut output_lines = 0usize;
    for line in lines {
        let separator = usize::from(!output.is_empty());
        if output
            .len()
            .saturating_add(separator)
            .saturating_add(line.len())
            > maximum_bytes
        {
            break;
        }
        if separator == 1 {
            output.push('\n');
        }
        output.push_str(line);
        output_lines += 1;
    }
    let details = json!({
        "content": output.clone(),
        "truncated": true,
        "truncatedBy": "bytes",
        "totalLines": lines.len(),
        "totalBytes": total_bytes,
        "outputLines": output_lines,
        "outputBytes": output.len(),
        "lastLinePartial": false,
        "firstLineExceedsLimit": false,
        "maxLines": 9_007_199_254_740_991u64,
        "maxBytes": maximum_bytes
    });
    (output, Some(details))
}

const NIBBLE_STR: &[u8; 16] = b"ZPMQVRWSNKTXJBYH";

pub fn hashline_tag(line_index: usize, line: &str, had_bom: bool) -> String {
    let mut significant = String::new();
    if had_bom && line_index == 0 {
        significant.push('\u{feff}');
    }
    significant.extend(
        line.trim_end_matches('\r')
            .chars()
            .filter(|c| !c.is_whitespace()),
    );
    let seed = if significant.chars().any(char::is_alphanumeric) {
        0
    } else {
        line_index as u32
    };
    let byte = (xxhash_rust::xxh32::xxh32(significant.as_bytes(), seed) & 0xff) as usize;
    format!(
        "{}#{}{}",
        line_index + 1,
        NIBBLE_STR[byte & 0x0f] as char,
        NIBBLE_STR[(byte >> 4) & 0x0f] as char
    )
}

pub fn snapshot_and_atomic_replace(
    path: &Path,
    expected: &[u8],
    replacement: &[u8],
) -> std::io::Result<()> {
    if replacement.len() > MAX_WRITE_BYTES {
        return Err(std::io::Error::other("replacement exceeds size limit"));
    }
    let before = std::fs::symlink_metadata(path)?;
    if before.file_type().is_symlink() || !before.is_file() {
        return Err(std::io::Error::other(
            "target must be a regular non-symlink file",
        ));
    }
    if std::fs::read(path)? != expected {
        return Err(std::io::Error::other(
            "file changed while edit was in progress",
        ));
    }
    let after = std::fs::symlink_metadata(path)?;
    if !same_file_identity(&before, &after) {
        return Err(std::io::Error::other(
            "file identity changed while edit was in progress",
        ));
    }
    let parent = path
        .parent()
        .ok_or_else(|| std::io::Error::other("missing parent"))?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    use std::io::Write as _;
    temp.write_all(replacement)?;
    temp.as_file().set_permissions(before.permissions())?;
    temp.as_file().sync_all()?;
    if std::fs::read(path)? != expected
        || !same_file_identity(&before, &std::fs::symlink_metadata(path)?)
    {
        return Err(std::io::Error::other("file changed before persist"));
    }
    temp.persist(path).map_err(|error| error.error)?;
    Ok(())
}

#[cfg(unix)]
fn same_file_identity(left: &std::fs::Metadata, right: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    left.dev() == right.dev() && left.ino() == right.ino() && left.len() == right.len()
}

#[cfg(not(unix))]
fn same_file_identity(left: &std::fs::Metadata, right: &std::fs::Metadata) -> bool {
    left.len() == right.len() && left.modified().ok() == right.modified().ok()
}

pub fn invalid(message: impl Into<String>) -> ToolError {
    ToolError::InvalidArguments(message.into())
}

pub fn execution(message: impl Into<String>) -> ToolError {
    ToolError::Execution(message.into())
}

pub fn json_value(raw: &RawValue) -> Result<Value, ToolError> {
    serde_json::from_str(raw.get()).map_err(|error| invalid(error.to_string()))
}

pub fn raw_json(value: Value) -> Arc<RawValue> {
    Arc::from(serde_json::value::to_raw_value(&value).expect("JSON values serialize as raw JSON"))
}

#[cfg(test)]
mod raw_json_tests {
    use super::*;

    #[test]
    fn tool_json_adapters_round_trip_generated_values() {
        let raw = raw_json(json!({"path":"src/lib.rs", "limit":12}));

        assert_eq!(
            json_value(&raw).unwrap(),
            json!({"path":"src/lib.rs", "limit":12})
        );
    }
}

#[cfg(test)]
mod path_tests {
    use super::*;

    #[test]
    fn line_output_truncation_keeps_complete_lines_and_reports_pi_details() {
        let lines = vec!["first".to_string(), "second".to_string()];

        let (output, details) = truncate_lines_by_bytes(&lines, 6);

        assert_eq!(output, "first");
        assert_eq!(
            details,
            Some(serde_json::json!({
                "content": "first",
                "truncated": true,
                "truncatedBy": "bytes",
                "totalLines": 2,
                "totalBytes": 12,
                "outputLines": 1,
                "outputBytes": 5,
                "lastLinePartial": false,
                "firstLineExceedsLimit": false,
                "maxLines": 9_007_199_254_740_991u64,
                "maxBytes": 6
            }))
        );
    }

    #[test]
    fn absolute_paths_are_not_confined_to_the_working_directory() {
        let root = tempfile::tempdir().unwrap();
        let cwd = root.path().join("project");
        let target = root.path().join("shared").join("SKILL.md");
        std::fs::create_dir(&cwd).unwrap();

        assert_eq!(
            resolve_to_cwd(&cwd, target.to_str().unwrap()).unwrap(),
            target
        );
    }

    #[test]
    fn parent_segments_may_resolve_outside_the_working_directory() {
        let root = tempfile::tempdir().unwrap();
        let cwd = root.path().join("project");
        std::fs::create_dir(&cwd).unwrap();

        assert_eq!(
            resolve_to_cwd(&cwd, "../shared/SKILL.md").unwrap(),
            root.path().join("shared").join("SKILL.md")
        );
    }

    #[test]
    fn empty_input_resolves_to_the_working_directory() {
        let root = tempfile::tempdir().unwrap();

        assert_eq!(resolve_to_cwd(root.path(), "").unwrap(), root.path());
    }

    #[test]
    fn leading_tilde_expands_to_the_user_home() {
        const WINDOWS_CHILD: &str = "PI_TOOL_SUPPORT_USERPROFILE_CHILD";
        if cfg!(windows) && std::env::var_os(WINDOWS_CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "path_tests::leading_tilde_expands_to_the_user_home",
                    "--nocapture",
                ])
                .env(WINDOWS_CHILD, "1")
                .env_remove("HOME")
                .env("USERPROFILE", r"C:\pi-tool-support-home")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "USERPROFILE fallback child failed\nstdout:\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        let root = tempfile::tempdir().unwrap();
        let home = user_home_dir().expect("a platform home directory is required");
        if cfg!(windows) && std::env::var_os(WINDOWS_CHILD).is_some() {
            assert_eq!(home, PathBuf::from(r"C:\pi-tool-support-home"));
        }
        assert_eq!(resolve_to_cwd(root.path(), "~").unwrap(), home);
        assert_eq!(
            resolve_to_cwd(root.path(), "~/.agents/skills/example/SKILL.md").unwrap(),
            home.join(".agents/skills/example/SKILL.md")
        );
    }

    #[test]
    fn tilde_prefixed_filenames_stay_literal_and_resolve_from_cwd() {
        let root = tempfile::tempdir().unwrap();

        assert_eq!(
            resolve_to_cwd(root.path(), "~draft.md").unwrap(),
            root.path().join("~draft.md")
        );
        assert_eq!(
            resolve_to_cwd(root.path(), "@~draft.md").unwrap(),
            root.path().join("~draft.md")
        );
    }

    #[test]
    fn relative_paths_resolve_from_cwd() {
        let root = tempfile::tempdir().unwrap();

        assert_eq!(
            resolve_to_cwd(root.path(), "relative/file.txt").unwrap(),
            root.path().join("relative/file.txt")
        );
    }

    #[test]
    fn tool_path_input_strips_at_and_normalizes_unicode_spaces() {
        let root = tempfile::tempdir().unwrap();

        for input in [
            "@folder\u{00a0}name/file.txt",
            "@folder\u{202f}name/file.txt",
        ] {
            assert_eq!(
                resolve_to_cwd(root.path(), input).unwrap(),
                root.path().join("folder name/file.txt")
            );
        }
    }

    #[test]
    fn file_urls_are_converted_to_local_paths() {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("folder name/file.txt");
        let url = url::Url::from_file_path(&target).unwrap();

        assert_eq!(resolve_to_cwd(root.path(), url.as_str()).unwrap(), target);
    }

    #[test]
    fn read_path_prefers_an_existing_path() {
        let root = tempfile::tempdir().unwrap();
        let actual = root.path().join("test-file.txt");
        std::fs::write(&actual, "content").unwrap();

        assert_eq!(
            resolve_read_path(root.path(), "test-file.txt").unwrap(),
            actual
        );
    }

    #[test]
    fn read_path_uses_macos_screenshot_space_variants_case_insensitively() {
        let root = tempfile::tempdir().unwrap();
        for marker in ["AM", "Am", "aM", "am", "PM", "Pm", "pM", "pm"] {
            let actual = root
                .path()
                .join(format!("Screenshot 1.00.00\u{202f}{marker}.png"));
            std::fs::write(&actual, "image").unwrap();

            assert_eq!(
                resolve_read_path(root.path(), &format!("Screenshot 1.00.00 {marker}.png"))
                    .unwrap(),
                actual
            );
        }
    }

    #[test]
    fn read_path_resolves_nfc_input_to_an_nfd_filename() {
        let root = tempfile::tempdir().unwrap();
        let actual = root.path().join("fileé.txt".nfd().collect::<String>());
        std::fs::write(&actual, "accent").unwrap();

        assert_eq!(
            std::fs::read_to_string(resolve_read_path(root.path(), "fileé.txt").unwrap()).unwrap(),
            "accent"
        );
    }

    #[test]
    fn read_path_resolves_straight_quote_to_a_curly_quote_filename() {
        let root = tempfile::tempdir().unwrap();
        let actual = root.path().join("Capture d\u{2019}cran.txt");
        std::fs::write(&actual, "quote").unwrap();

        assert_eq!(
            resolve_read_path(root.path(), "Capture d'cran.txt").unwrap(),
            actual
        );
    }

    #[test]
    fn read_path_resolves_combined_nfd_and_curly_quote_filename() {
        let root = tempfile::tempdir().unwrap();
        let actual_name = "Capture d\u{2019}écran.txt".nfd().collect::<String>();
        let actual = root.path().join(actual_name);
        std::fs::write(&actual, "capture").unwrap();

        let resolved = resolve_read_path(root.path(), "Capture d'écran.txt").unwrap();
        assert_eq!(std::fs::read_to_string(resolved).unwrap(), "capture");
    }
}
