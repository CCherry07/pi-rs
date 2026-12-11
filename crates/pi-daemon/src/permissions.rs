use std::collections::BTreeSet;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::AccessProfile;

/// Configurable permission tier for verified Owner sessions in unattended daemon mode.
///
/// Never relaxes [`AccessProfile::GuestOncall`] isolation, and [`OwnerPermissionMode::TrustOwner`]
/// still enforces strict unattended safety rules during background wakes (`is_background_wake`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OwnerPermissionMode {
    /// Strictest fail-closed gate: original core read-only builtins only.
    Strict,
    /// Recommended default: adds read-only first-party tools (`skill_view`, `skills_list`,
    /// `wait_agent`, `list_agents`, `interrupt_agent`) while still gating shell mutations,
    /// subagent spawning, and out-of-worktree file edits.
    #[default]
    Balanced,
    /// Trust verified Owner interactive messages (`!is_background_wake`): execute without
    /// approval prompts while keeping `GuestOncall` and background wakes (`is_background_wake`)
    /// strictly gated.
    #[serde(alias = "trust_owner", alias = "trustOwner")]
    TrustOwner,
}

impl OwnerPermissionMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Strict => "strict",
            Self::Balanced => "balanced",
            Self::TrustOwner => "trust-owner",
        }
    }
}

impl fmt::Display for OwnerPermissionMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for OwnerPermissionMode {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "strict" => Ok(Self::Strict),
            "balanced" => Ok(Self::Balanced),
            "trust-owner" | "trust_owner" | "trustowner" => Ok(Self::TrustOwner),
            other => Err(format!(
                "invalid daemon permission mode `{other}`: expected `strict`, `balanced`, or `trust-owner`"
            )),
        }
    }
}

/// Outcome of [`UnattendedPolicy::evaluate`] for a candidate tool invocation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum PolicyDecision {
    /// Pre-authorized read-only or isolated-worktree action; execute without prompting.
    Allow,
    /// Requires owner approval; pause at 0 extra LLM turns when unattended.
    DeferForApproval { summary: String },
    /// Hard-denied (such as Guest Oncall attempting write/shell access); never escalates to Outbox.
    Deny { reason: String },
}

impl PolicyDecision {
    pub fn is_allow(&self) -> bool {
        matches!(self, Self::Allow)
    }

    pub fn is_defer(&self) -> bool {
        matches!(self, Self::DeferForApproval { .. })
    }

    pub fn is_deny(&self) -> bool {
        matches!(self, Self::Deny { .. })
    }
}

/// Three-tier unattended risk classifier (`Allow` | `DeferForApproval` | `Deny`).
#[derive(Debug, Clone, Default)]
pub struct UnattendedPolicy {
    permission_mode: OwnerPermissionMode,
    extra_readonly_tools: BTreeSet<String>,
}

impl UnattendedPolicy {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_permission_mode(mut self, mode: OwnerPermissionMode) -> Self {
        self.permission_mode = mode;
        self
    }

    pub fn permission_mode(&self) -> OwnerPermissionMode {
        self.permission_mode
    }

    /// Registers additional host-verified read-only tools (such as read-only MCP tools).
    pub fn with_readonly_tools(
        mut self,
        tools: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        for tool in tools {
            let trimmed = tool.into().trim().to_owned();
            if !trimmed.is_empty() {
                self.extra_readonly_tools.insert(trimmed);
            }
        }
        self
    }

    pub fn is_extra_readonly_tool(&self, tool_name: &str) -> bool {
        self.extra_readonly_tools.contains(tool_name)
    }

    pub fn evaluate(
        &self,
        profile: &AccessProfile,
        tool_name: &str,
        canonical_args: &Value,
    ) -> PolicyDecision {
        let tool = tool_name.trim();
        match profile {
            AccessProfile::GuestOncall { workspace } => {
                if is_guest_readonly_builtin(tool) || self.extra_readonly_tools.contains(tool) {
                    PolicyDecision::Allow
                } else {
                    PolicyDecision::Deny {
                        reason: format!(
                            "Tool `{tool}` is denied for GuestOncall sessions (workspace {workspace:?} allows read-only inspection only)."
                        ),
                    }
                }
            }
            AccessProfile::Owner {
                in_isolated_worktree,
                allowlisted_build_commands,
                is_background_wake,
            } => {
                if self.permission_mode == OwnerPermissionMode::TrustOwner && !*is_background_wake {
                    return PolicyDecision::Allow;
                }
                if is_owner_always_allowed_builtin(tool)
                    || (self.permission_mode != OwnerPermissionMode::Strict
                        && is_owner_balanced_readonly_builtin(tool))
                    || self.extra_readonly_tools.contains(tool)
                {
                    return PolicyDecision::Allow;
                }

                match tool {
                    "schedule" => match canonical_args.get("action").and_then(Value::as_str) {
                        Some("follow_up" | "list" | "history") => PolicyDecision::Allow,
                        Some(action) if *is_background_wake => PolicyDecision::Deny {
                            reason: format!(
                                "Schedule action `{action}` is denied during background wakes (only `follow_up`, `list`, and `history` are permitted without direct human prompt)."
                            ),
                        },
                        None if *is_background_wake => PolicyDecision::Deny {
                            reason:
                                "Schedule invocation without a read-only or `follow_up` action is denied during background wakes."
                                    .to_owned(),
                        },
                        Some("create" | "pause" | "resume" | "remove" | "run_now") => {
                            PolicyDecision::Allow
                        }
                        Some(action) => PolicyDecision::DeferForApproval {
                            summary: format!(
                                "Schedule action `{action}` modifies standing schedules and requires owner approval."
                            ),
                        },
                        None => PolicyDecision::DeferForApproval {
                            summary:
                                "Schedule invocation without a read-only or `follow_up` action requires owner approval."
                                    .to_owned(),
                        },
                    },
                    "write" | "edit" | "hashline_edit" | "apply_patch" => {
                        if *in_isolated_worktree {
                            PolicyDecision::Allow
                        } else {
                            let target_hint = canonical_args
                                .get("path")
                                .and_then(Value::as_str)
                                .map(|path| format!(" on `{}`", summarize_snippet(path, 80)))
                                .unwrap_or_default();
                            PolicyDecision::DeferForApproval {
                                summary: format!(
                                    "File modification via `{tool}`{target_hint} outside an isolated worktree requires `workspace_enter` or owner approval."
                                ),
                            }
                        }
                    }
                    "bash" => match canonical_args.get("command").and_then(Value::as_str) {
                        Some(cmd) => {
                            if is_safe_readonly_shell_command(cmd)
                                || (*in_isolated_worktree
                                    && matches_allowlisted_build_command(
                                        cmd,
                                        allowlisted_build_commands,
                                    ))
                            {
                                PolicyDecision::Allow
                            } else {
                                PolicyDecision::DeferForApproval {
                                    summary: format!(
                                        "Shell command `{}` requires owner approval.",
                                        summarize_snippet(cmd, 120)
                                    ),
                                }
                            }
                        }
                        None => PolicyDecision::DeferForApproval {
                            summary:
                                "Shell invocation without a string `command` argument requires owner approval."
                                    .to_owned(),
                        },
                    },
                    _ => PolicyDecision::DeferForApproval {
                        summary: format!(
                            "Tool `{tool}` is not pre-authorized for unattended execution and requires owner approval."
                        ),
                    },
                }
            }
        }
    }
}

fn is_guest_readonly_builtin(tool: &str) -> bool {
    matches!(
        tool,
        "read"
            | "grep"
            | "find"
            | "ls"
            | "tool_search"
            | "outbox_send"
            | "channel_thread_context"
            | "mcp_resources"
    )
}

fn is_owner_always_allowed_builtin(tool: &str) -> bool {
    is_guest_readonly_builtin(tool)
        || matches!(
            tool,
            "workspace_enter" | "session_search" | "memory_search" | "memory"
        )
}

fn is_owner_balanced_readonly_builtin(tool: &str) -> bool {
    matches!(
        tool,
        "skill_view" | "skills_list" | "wait_agent" | "list_agents" | "interrupt_agent"
    )
}

fn summarize_snippet(raw: &str, max_chars: usize) -> String {
    let trimmed = raw.trim();
    let mut out = String::new();
    for (idx, ch) in trimmed.chars().enumerate() {
        if idx >= max_chars {
            out.push_str("...");
            break;
        }
        if ch.is_control() {
            out.push(' ');
        } else {
            out.push(ch);
        }
    }
    out
}

/// Maximum number of `&&`-chained read-only commands permitted in a single shell invocation.
const MAX_READONLY_CHAIN_SEGMENTS: usize = 8;

/// Fail-closed static classifier for single or `&&`-chained read-only diagnostic shell commands.
///
/// Allows `&&`-chained sequences only when every segment independently passes single-command
/// read-only validation (bounded to 8 segments). Rejects single `&`, `&&&`, `;`, pipes, `||`,
/// redirections, subshells, process substitutions, variable expansions, leading environment
/// assignments, path-qualified binaries, and flags capable of mutating files, spawning child
/// commands, or blocking indefinitely.
pub fn is_safe_readonly_shell_command(cmd: &str) -> bool {
    let Some(segments) = split_readonly_and_chain(cmd) else {
        return false;
    };
    segments
        .into_iter()
        .all(is_safe_readonly_single_shell_command)
}

fn split_readonly_and_chain(cmd: &str) -> Option<Vec<&str>> {
    let bytes = cmd.as_bytes();
    let mut segments = Vec::new();
    let mut seg_start = 0_usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut idx = 0_usize;

    while idx < bytes.len() {
        let ch = bytes[idx];
        if in_single {
            if ch == b'\'' {
                in_single = false;
            }
            idx += 1;
        } else if in_double {
            match ch {
                b'"' => {
                    in_double = false;
                    idx += 1;
                }
                b'\\' => {
                    if idx + 1 >= bytes.len() {
                        return None;
                    }
                    idx += 2;
                }
                _ => idx += 1,
            }
        } else {
            match ch {
                b'\'' => {
                    in_single = true;
                    idx += 1;
                }
                b'"' => {
                    in_double = true;
                    idx += 1;
                }
                b'\\' => {
                    if idx + 1 >= bytes.len() {
                        return None;
                    }
                    idx += 2;
                }
                b'&' => {
                    // Allow harmless `2>&1` or `&>/dev/null` tokens to reach single-segment
                    // validation (which strictly rejects any non-/dev/null target).
                    let is_stderr_to_stdout = idx >= 2
                        && &bytes[idx - 2..idx] == b"2>"
                        && idx + 1 < bytes.len()
                        && bytes[idx + 1] == b'1'
                        && (idx == 2 || bytes[idx - 3].is_ascii_whitespace())
                        && (idx + 2 == bytes.len() || bytes[idx + 2].is_ascii_whitespace());
                    let is_combined_redir = idx + 1 < bytes.len()
                        && bytes[idx + 1] == b'>'
                        && (idx == seg_start || bytes[idx - 1].is_ascii_whitespace());
                    if is_stderr_to_stdout || is_combined_redir {
                        idx += 1;
                        continue;
                    }
                    if idx + 1 >= bytes.len() || bytes[idx + 1] != b'&' {
                        return None;
                    }
                    if idx + 2 < bytes.len() && bytes[idx + 2] == b'&' {
                        return None;
                    }
                    let segment = cmd[seg_start..idx].trim();
                    if segment.is_empty() {
                        return None;
                    }
                    segments.push(segment);
                    if segments.len() >= MAX_READONLY_CHAIN_SEGMENTS {
                        return None;
                    }
                    idx += 2;
                    seg_start = idx;
                }
                _ => idx += 1,
            }
        }
    }

    if in_single || in_double {
        return None;
    }

    let tail = cmd[seg_start..].trim();
    if tail.is_empty() {
        return None;
    }
    segments.push(tail);
    Some(segments)
}

fn is_safe_readonly_single_shell_command(cmd: &str) -> bool {
    let Some(cleaned) = strip_safe_dev_null_redirections(cmd) else {
        return false;
    };
    let Some(tokens) = tokenize_simple_shell_words(&cleaned) else {
        return false;
    };
    let Some((program, args)) = tokens.split_first() else {
        return false;
    };
    if program.is_empty()
        || program.contains('=')
        || program.contains('/')
        || program.contains('\\')
    {
        return false;
    }

    match program.as_str() {
        "pwd" => args.iter().all(|arg| matches!(arg.as_str(), "-L" | "-P")),
        "whoami" => args.is_empty(),
        "uname" => args.iter().all(|arg| {
            arg == "--all"
                || (arg.starts_with('-')
                    && arg.len() > 1
                    && arg[1..].chars().all(|ch| {
                        matches!(ch, 'a' | 's' | 'r' | 'm' | 'n' | 'v' | 'p' | 'i' | 'o')
                    }))
        }),
        "date" => !args
            .iter()
            .any(|arg| arg == "-s" || arg.starts_with("-s") || arg.starts_with("--set")),
        "ls" | "cat" | "head" | "wc" => true,
        "tail" => !args.iter().any(|arg| is_tail_follow_flag(arg)),
        "rg" => !args.iter().any(|arg| {
            arg == "--pre"
                || arg.starts_with("--pre=")
                || arg == "--pre-glob"
                || arg.starts_with("--pre-glob=")
                || arg == "--hostname-bin"
                || arg.starts_with("--hostname-bin=")
                || arg == "--search-zip"
                || (arg.starts_with('-')
                    && !arg.starts_with("--")
                    && arg[1..].chars().any(|ch| ch == 'z'))
        }),
        "grep" => true,
        "find" => !args.iter().any(|arg| is_dangerous_find_arg(arg)),
        "git" => is_safe_readonly_git_invocation(args),
        _ => false,
    }
}

fn matches_allowlisted_build_command(cmd: &str, allowlist: &[String]) -> bool {
    let Some(cmd_tokens) = tokenize_simple_shell_words(cmd) else {
        return false;
    };
    if cmd_tokens.is_empty() || cmd_tokens[0].contains('=') {
        return false;
    }

    allowlist.iter().any(|allowed| {
        tokenize_simple_shell_words(allowed).is_some_and(|allowed_tokens| {
            !allowed_tokens.is_empty()
                && !allowed_tokens[0].contains('=')
                && allowed_tokens == cmd_tokens
        })
    })
}

fn is_tail_follow_flag(arg: &str) -> bool {
    if arg == "--follow" || arg.starts_with("--follow=") {
        return true;
    }
    if arg.starts_with('-') && !arg.starts_with("--") {
        return arg[1..].chars().any(|ch| ch == 'f' || ch == 'F');
    }
    false
}

fn is_dangerous_find_arg(arg: &str) -> bool {
    matches!(
        arg,
        "-exec"
            | "-execdir"
            | "-ok"
            | "-okdir"
            | "-delete"
            | "-fls"
            | "-fprint"
            | "-fprint0"
            | "-fprintf"
    ) || arg.starts_with("-exec")
        || arg.starts_with("-ok")
        || arg.starts_with("-delete")
        || arg.starts_with("-fprint")
        || arg.starts_with("-fls")
}

fn is_safe_readonly_git_invocation(args: &[String]) -> bool {
    let mut idx = 0;
    while idx < args.len() {
        match args[idx].as_str() {
            "--no-pager" | "--no-optional-locks" => {
                idx += 1;
            }
            "-C" => {
                let Some(dir) = args.get(idx + 1) else {
                    return false;
                };
                if dir.trim().is_empty() {
                    return false;
                }
                idx += 2;
            }
            flag if flag.starts_with('-') => {
                // Reject `-c key=val`, `--config-env`, `--exec-path`, `--git-dir`, etc.
                return false;
            }
            _ => break,
        }
    }

    let Some(subcommand) = args.get(idx).map(String::as_str) else {
        return false;
    };
    let rest = &args[idx + 1..];

    match subcommand {
        "status" | "rev-parse" => true,
        "diff" | "log" | "show" => !rest.iter().any(|arg| {
            (arg.starts_with('-') && !arg.starts_with("--") && arg[1..].chars().any(|ch| ch == 'o'))
                || arg == "--output"
                || arg.starts_with("--output=")
                || arg == "--ext-diff"
                || arg == "--no-index"
        }),
        "branch" => rest.iter().all(|arg| {
            matches!(
                arg.as_str(),
                "--show-current"
                    | "-a"
                    | "--all"
                    | "-r"
                    | "--remotes"
                    | "-v"
                    | "-vv"
                    | "--verbose"
                    | "--list"
            )
        }),
        _ => false,
    }
}

/// Tokenizes a single simple shell command while rejecting all shell metacharacters,
/// redirections, pipes, chaining operators, subshells, expansions, comments, and unclosed quotes.
/// Strips only harmless standalone `/dev/null` output redirections (`>/dev/null`, `1>/dev/null`,
/// `2>/dev/null`, `&>/dev/null`, `>>/dev/null`, and `2>&1`) outside quotes, failing closed on any
/// other redirection or shell operator.
fn strip_safe_dev_null_redirections(cmd: &str) -> Option<String> {
    let bytes = cmd.as_bytes();
    let mut out = String::with_capacity(cmd.len());
    let mut in_single = false;
    let mut in_double = false;
    let mut idx = 0_usize;

    while idx < bytes.len() {
        let ch = bytes[idx];
        if in_single {
            if ch == b'\'' {
                in_single = false;
            }
            let c = cmd[idx..].chars().next()?;
            out.push(c);
            idx += c.len_utf8();
            continue;
        }
        if in_double {
            if ch == b'\\' {
                if idx + 1 >= bytes.len() {
                    return None;
                }
                let next_char = cmd[idx + 1..].chars().next()?;
                out.push('\\');
                out.push(next_char);
                idx += 1 + next_char.len_utf8();
                continue;
            }
            if ch == b'"' {
                in_double = false;
            }
            let c = cmd[idx..].chars().next()?;
            out.push(c);
            idx += c.len_utf8();
            continue;
        }

        if ch == b'\'' {
            in_single = true;
            out.push('\'');
            idx += 1;
            continue;
        }
        if ch == b'"' {
            in_double = true;
            out.push('"');
            idx += 1;
            continue;
        }
        if ch == b'\\' {
            if idx + 1 >= bytes.len() {
                return None;
            }
            let next_char = cmd[idx + 1..].chars().next()?;
            out.push('\\');
            out.push(next_char);
            idx += 1 + next_char.len_utf8();
            continue;
        }

        let at_word_start = idx == 0 || bytes[idx - 1].is_ascii_whitespace();
        if at_word_start && let Some(after) = match_safe_null_redirection(cmd, idx) {
            out.push(' ');
            idx = after;
            continue;
        }

        if ch == b'>' || ch == b'&' {
            return None;
        }

        let c = cmd[idx..].chars().next()?;
        out.push(c);
        idx += c.len_utf8();
    }

    if in_single || in_double {
        return None;
    }
    Some(out)
}

fn match_safe_null_redirection(cmd: &str, start: usize) -> Option<usize> {
    let rest = &cmd[start..];
    // `2>&1` followed by whitespace or end-of-segment.
    if let Some(after_merge) = rest.strip_prefix("2>&1") {
        if after_merge.is_empty() || after_merge.as_bytes()[0].is_ascii_whitespace() {
            return Some(start + 4);
        }
        return None;
    }

    // Optional fd prefix (`1`, `2`, `&`) + `>` or `>>` + optional spaces + `/dev/null` + boundary.
    let mut pos = start;
    let bytes = cmd.as_bytes();
    if pos < bytes.len() && matches!(bytes[pos], b'1' | b'2' | b'&') {
        if pos + 1 < bytes.len() && bytes[pos + 1] == b'>' {
            pos += 1;
        } else {
            return None;
        }
    }
    if pos >= bytes.len() || bytes[pos] != b'>' {
        return None;
    }
    pos += 1;
    if pos < bytes.len() && bytes[pos] == b'>' {
        pos += 1;
    }
    while pos < bytes.len() && matches!(bytes[pos], b' ' | b'\t') {
        pos += 1;
    }
    let target = "/dev/null";
    if !cmd[pos..].starts_with(target) {
        return None;
    }
    pos += target.len();
    if pos == bytes.len() || bytes[pos].is_ascii_whitespace() {
        Some(pos)
    } else {
        None
    }
}

fn tokenize_simple_shell_words(cmd: &str) -> Option<Vec<String>> {
    let trimmed = cmd.trim();
    if trimmed.is_empty() {
        return None;
    }

    for ch in trimmed.chars() {
        if ch == '\n'
            || ch == '\r'
            || ch == '\0'
            || (ch.is_control() && ch != '\t')
            || matches!(ch, ';' | '|' | '&' | '>' | '<' | '`' | '$' | '(' | ')')
        {
            return None;
        }
    }

    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut has_token = false;
    let mut in_single = false;
    let mut in_double = false;
    let mut chars = trimmed.chars();

    while let Some(ch) = chars.next() {
        if in_single {
            if ch == '\'' {
                in_single = false;
            } else {
                current.push(ch);
            }
        } else if in_double {
            match ch {
                '"' => in_double = false,
                '\\' => {
                    let escaped = chars.next()?;
                    if matches!(escaped, '"' | '\\') {
                        current.push(escaped);
                    } else {
                        current.push('\\');
                        current.push(escaped);
                    }
                }
                other => current.push(other),
            }
        } else {
            match ch {
                ' ' | '\t' => {
                    if has_token {
                        tokens.push(std::mem::take(&mut current));
                        has_token = false;
                    }
                }
                '#' if !has_token => {
                    return None;
                }
                '{' | '}' | '*' | '?' | '[' | ']' => {
                    return None;
                }
                '\'' => {
                    in_single = true;
                    has_token = true;
                }
                '"' => {
                    in_double = true;
                    has_token = true;
                }
                '\\' => {
                    let escaped = chars.next()?;
                    current.push(escaped);
                    has_token = true;
                }
                other => {
                    current.push(other);
                    has_token = true;
                }
            }
        }
    }

    if in_single || in_double {
        return None;
    }
    if has_token {
        tokens.push(current);
    }
    (!tokens.is_empty()).then_some(tokens)
}

/// Formats `value` into deterministic RFC-8785 / sorted-key canonical JSON without
/// insignificant whitespace (independent of `serde_json`'s `preserve_order` feature).
pub fn canonical_json_string(value: &Value) -> String {
    let mut out = String::new();
    write_canonical_json(value, &mut out);
    out
}

fn write_canonical_json(value: &Value, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(number) => {
            if number.as_i64().is_none()
                && number.as_u64().is_none()
                && number.as_f64() == Some(0.0)
            {
                out.push('0');
            } else {
                out.push_str(&serde_json::to_string(number).expect("serialize JSON number"));
            }
        }
        Value::String(text) => {
            out.push_str(&serde_json::to_string(text).expect("serialize JSON string"));
        }
        Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                write_canonical_json(item, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            entries.sort_by(|(left, _), (right, _)| left.encode_utf16().cmp(right.encode_utf16()));
            out.push('{');
            for (index, (key, item)) in entries.into_iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::to_string(key).expect("serialize JSON key"));
                out.push(':');
                write_canonical_json(item, out);
            }
            out.push('}');
        }
    }
}

/// Computes the lowercase hex SHA-256 digest over [`canonical_json_string`].
pub fn canonical_args_hash(value: &Value) -> String {
    canonical_args_hash_str(&canonical_json_string(value))
}

pub(crate) fn canonical_args_hash_str(canonical_json: &str) -> String {
    let digest = Sha256::digest(canonical_json.as_bytes());
    let mut hex = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn shell_classifier_rejects_unquoted_brace_and_glob_expansion_hostname_bin_and_bundled_git_o() {
        for smuggled in [
            "find . {-print,-delete}",
            "rg {foo,--pre=sh} Cargo.toml",
            "git diff {HEAD,--output=/tmp/pwn}",
            "find . -*",
            "rg --* pattern",
            "ls src/*.rs",
            "ls src/?.rs",
            "ls src/[a-z].rs",
            "rg --hyperlink-format '{host}' --hostname-bin ./script.sh pattern",
            "rg --hyperlink-format '{host}' --hostname-bin=./script.sh pattern",
            "git show -so/tmp/out",
            "git log -1o/tmp/out",
            "git diff -po/tmp/out",
        ] {
            assert!(
                !is_safe_readonly_shell_command(smuggled),
                "expected shell classifier to fail closed on {smuggled:?}"
            );
        }

        // Quoted globs/braces are literal argv characters in bash (zero brace/glob expansion),
        // and git double-dash `--oneline` must remain allowed.
        for quoted_safe in [
            "find . -name '*.rs'",
            "rg \"foo*\" Cargo.toml",
            "rg 'a[0-9]+' Cargo.toml",
            "git log -n 5 --oneline",
        ] {
            assert!(
                is_safe_readonly_shell_command(quoted_safe),
                "expected quoted literal pattern or --oneline to stay allowed: {quoted_safe:?}"
            );
        }

        // Double-quote backslash escaping must match POSIX/bash: `\` only escapes `"` and `\`
        // inside double quotes, preserving `\` before ordinary characters.
        assert_eq!(
            tokenize_simple_shell_words(r#"rg "a\"b\\c\d" Cargo.toml"#),
            Some(vec![
                "rg".to_owned(),
                r#"a"b\c\d"#.to_owned(),
                "Cargo.toml".to_owned(),
            ])
        );

        // Allowlisted build commands must also reject unquoted brace/glob flag smuggling.
        let policy = UnattendedPolicy::new();
        let owner_worktree = AccessProfile::Owner {
            in_isolated_worktree: true,
            allowlisted_build_commands: vec!["cargo test".to_owned()],
            is_background_wake: false,
        };
        assert!(
            policy
                .evaluate(
                    &owner_worktree,
                    "bash",
                    &json!({ "command": "cargo {test,publish}" })
                )
                .is_defer(),
            "allowlisted build command evaluation must reject unquoted brace expansion"
        );
    }

    #[test]
    fn background_wake_denies_standing_schedule_mutation_while_direct_owner_allows_it() {
        let policy = UnattendedPolicy::new();
        let foreground_owner = AccessProfile::owner();
        let background_owner = AccessProfile::owner_background();

        for always_allowed in [
            json!({ "action": "follow_up", "schedule": "in 5m", "prompt": "recheck CI" }),
            json!({ "action": "list" }),
            json!({ "action": "history" }),
        ] {
            assert_eq!(
                policy.evaluate(&foreground_owner, "schedule", &always_allowed),
                PolicyDecision::Allow
            );
            assert_eq!(
                policy.evaluate(&background_owner, "schedule", &always_allowed),
                PolicyDecision::Allow
            );
        }

        for standing_mutation in [
            json!({ "action": "create", "name": "cron", "schedule": "every 5m", "prompt": "check" }),
            json!({ "action": "pause", "job_id": "job-1" }),
            json!({ "action": "resume", "job_id": "job-1" }),
            json!({ "action": "remove", "job_id": "job-1" }),
            json!({ "action": "run_now", "job_id": "job-1" }),
        ] {
            assert_eq!(
                policy.evaluate(&foreground_owner, "schedule", &standing_mutation),
                PolicyDecision::Allow,
                "direct human Owner prompt should allow schedule action: {standing_mutation}"
            );
            assert!(
                policy
                    .evaluate(&background_owner, "schedule", &standing_mutation)
                    .is_deny(),
                "background wake MUST hard-deny standing schedule mutation without deferral: {standing_mutation}"
            );
        }

        assert!(
            policy
                .evaluate(&background_owner, "schedule", &json!({}))
                .is_deny(),
            "background wake schedule call with missing action must hard-deny"
        );
        assert!(
            policy
                .evaluate(&foreground_owner, "schedule", &json!({}))
                .is_defer(),
            "foreground Owner schedule call with missing action must fail closed via deferral"
        );
    }

    #[test]
    fn shell_classifier_allows_pure_readonly_and_chains_while_failing_closed_on_unsafe_chains() {
        for safe_chain in [
            "git status && git log -n 3",
            "git status -sb && git log -n 3 --oneline",
            "git -C /tmp/repo status && git -C /tmp/repo log -n 3 --oneline",
            "pwd && git rev-parse HEAD && git branch --show-current",
            "ls -la && wc -l Cargo.toml && head -n 5 Cargo.toml",
            "pwd && pwd && pwd && pwd && pwd && pwd && pwd && pwd",
        ] {
            assert!(
                is_safe_readonly_shell_command(safe_chain),
                "expected pure read-only && chain to pass: {safe_chain:?}"
            );
        }

        for unsafe_chain in [
            "git status && git push",
            "git status && rm -rf /tmp/x",
            "git status && cd /etc && ls",
            "git status & git log -n 3",
            "git status &&& git log -n 3",
            "git status && ",
            "&& git status",
            "git status && && git log -n 3",
            "git status && (git log -n 3)",
            "git status && git log -n 3 > /tmp/out",
            "git status && $(whoami)",
            "git status \\&& git log -n 3",
            "git status ; git log -n 3",
            "git status || git log -n 3",
            "git status && 'unclosed",
            "pwd && pwd && pwd && pwd && pwd && pwd && pwd && pwd && pwd",
        ] {
            assert!(
                !is_safe_readonly_shell_command(unsafe_chain),
                "expected unsafe/malformed && chain to fail closed: {unsafe_chain:?}"
            );
        }
    }

    #[test]
    fn shell_classifier_allows_harmless_dev_null_redirections_and_rejects_other_targets() {
        for safe in [
            "git status 2>/dev/null",
            "git status 2> /dev/null",
            "git log -n 3 >/dev/null",
            "git log -n 3 1>/dev/null",
            "git log -n 3 &>/dev/null",
            "git log -n 3 >>/dev/null",
            "git log -n 3 2>&1",
            "git status 2>/dev/null && git log -n 3 --oneline 2>&1",
            "ls -la &>/dev/null && pwd",
        ] {
            assert!(
                is_safe_readonly_shell_command(safe),
                "expected harmless /dev/null redirection to pass: {safe:?}"
            );
        }

        for unsafe_redir in [
            "git status > /tmp/out",
            "git status 2>/tmp/err",
            "git status >/dev/null.txt",
            "git status >/dev/null2",
            "git status 12>/dev/null",
            "git status foo>/dev/null",
            "git status 2>&1foo",
            "git status &>/tmp/pwn",
            "git status & /dev/null",
            "git status </dev/null",
            "git status 2>/dev/null; rm -rf /",
        ] {
            assert!(
                !is_safe_readonly_shell_command(unsafe_redir),
                "expected unsafe redirection to fail closed: {unsafe_redir:?}"
            );
        }
    }

    #[test]
    fn owner_permission_modes_enforce_strict_balanced_and_trust_owner_boundaries() {
        let owner_fg = AccessProfile::owner();
        let owner_bg = AccessProfile::owner_background();
        let guest = AccessProfile::guest_oncall("my-repo");

        let strict = UnattendedPolicy::new().with_permission_mode(OwnerPermissionMode::Strict);
        let balanced = UnattendedPolicy::new().with_permission_mode(OwnerPermissionMode::Balanced);
        let trust = UnattendedPolicy::new().with_permission_mode(OwnerPermissionMode::TrustOwner);

        // Balanced allows read-only first-party tools (`skill_view`, `wait_agent`, etc.) while Strict defers them.
        for tool in [
            "skill_view",
            "skills_list",
            "wait_agent",
            "list_agents",
            "interrupt_agent",
        ] {
            assert!(
                strict.evaluate(&owner_fg, tool, &json!({})).is_defer(),
                "strict mode should defer `{tool}`"
            );
            assert_eq!(
                balanced.evaluate(&owner_fg, tool, &json!({})),
                PolicyDecision::Allow,
                "balanced mode should allow read-only `{tool}`"
            );
            assert!(
                balanced.evaluate(&guest, tool, &json!({})).is_deny(),
                "GuestOncall must still deny `{tool}` in balanced mode"
            );
        }

        // Balanced still defers `spawn_agent`, mutating bash, and out-of-worktree writes.
        assert!(
            balanced
                .evaluate(&owner_fg, "spawn_agent", &json!({"agent": "scout"}))
                .is_defer()
        );
        assert!(
            balanced
                .evaluate(&owner_fg, "bash", &json!({"command": "touch /tmp/x"}))
                .is_defer()
        );

        // TrustOwner allows interactive Owner calls without approval, while keeping background
        // wakes and GuestOncall strictly gated.
        assert_eq!(
            trust.evaluate(&owner_fg, "spawn_agent", &json!({"agent": "scout"})),
            PolicyDecision::Allow
        );
        assert_eq!(
            trust.evaluate(&owner_fg, "bash", &json!({"command": "touch /tmp/x"})),
            PolicyDecision::Allow
        );
        assert!(
            trust
                .evaluate(&owner_bg, "bash", &json!({"command": "touch /tmp/x"}))
                .is_defer(),
            "TrustOwner must NOT bypass approval on background wakes"
        );
        assert!(
            trust
                .evaluate(&guest, "bash", &json!({"command": "touch /tmp/x"}))
                .is_deny(),
            "TrustOwner must NEVER relax GuestOncall isolation"
        );
        assert!(
            trust
                .evaluate(&owner_bg, "schedule", &json!({"action": "create"}))
                .is_deny(),
            "TrustOwner must still hard-deny standing schedule mutation during background wakes"
        );

        // Parse roundtrip check.
        assert_eq!(
            "strict".parse::<OwnerPermissionMode>(),
            Ok(OwnerPermissionMode::Strict)
        );
        assert_eq!(
            "balanced".parse::<OwnerPermissionMode>(),
            Ok(OwnerPermissionMode::Balanced)
        );
        assert_eq!(
            "trust-owner".parse::<OwnerPermissionMode>(),
            Ok(OwnerPermissionMode::TrustOwner)
        );
        assert_eq!(
            "trustOwner".parse::<OwnerPermissionMode>(),
            Ok(OwnerPermissionMode::TrustOwner)
        );
        assert!("unknown".parse::<OwnerPermissionMode>().is_err());
    }
}
