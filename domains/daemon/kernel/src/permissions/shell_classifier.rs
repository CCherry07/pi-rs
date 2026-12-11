use super::rules::wildcard_match;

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

pub(super) fn matches_allowlisted_build_command(cmd: &str, allowlist: &[String]) -> bool {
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

pub(super) fn suggest_safe_bash_allow_rule(cmd: &str) -> Option<String> {
    let cleaned = strip_safe_dev_null_redirections(cmd)?;
    let tokens = tokenize_simple_shell_words(&cleaned)?;
    let (program, args) = tokens.split_first()?;
    if program.is_empty()
        || program.contains('=')
        || program.contains('/')
        || program.contains('\\')
        || program.contains(['(', ')', '*'])
    {
        return None;
    }

    // Subcommand-structured developer CLIs: suggest `Bash(<prog> <subcommand> *)`.
    if matches!(
        program.as_str(),
        "cargo"
            | "git"
            | "npm"
            | "pnpm"
            | "yarn"
            | "bun"
            | "go"
            | "docker"
            | "gh"
            | "rustup"
            | "uv"
            | "pip"
            | "pip3"
            | "brew"
            | "mise"
            | "just"
            | "make"
    ) {
        let sub = args
            .iter()
            .find(|arg| !arg.starts_with('-'))
            .map(String::as_str)?;
        if sub.is_empty() || sub.contains(['/', '\\', '(', ')', '*', ' ', '\t']) {
            return None;
        }
        // Double-guard high-risk subcommands even if somehow not caught above.
        if (program == "git" && matches!(sub, "push" | "reset" | "clean"))
            || matches!(sub, "publish" | "delete" | "destroy" | "merge")
        {
            return None;
        }
        return Some(format!("Bash({program} {sub} *)"));
    }

    // Single-purpose safe dev utilities: suggest `Bash(<prog> *)` (or exact `Bash(<prog>)`).
    if matches!(
        program.as_str(),
        "pytest"
            | "vitest"
            | "jest"
            | "eslint"
            | "prettier"
            | "tsc"
            | "ruff"
            | "mypy"
            | "curl"
            | "jq"
            | "rg"
            | "find"
            | "ls"
            | "cat"
            | "head"
            | "tail"
            | "wc"
            | "grep"
            | "diff"
            | "tree"
            | "mkdir"
            | "touch"
            | "cp"
            | "mv"
    ) {
        return if args.is_empty() {
            Some(format!("Bash({program})"))
        } else {
            Some(format!("Bash({program} *)"))
        };
    }

    // Never offer blanket allow rules for shells, interpreters, or arbitrary binaries.
    None
}

pub(super) fn extract_git_subcommand(args: &[String]) -> Option<(&str, &[String])> {
    let mut idx = 0;
    while idx < args.len() {
        match args[idx].as_str() {
            "-C" | "-c" | "--git-dir" | "--work-tree" | "--namespace" | "--config-env" => {
                idx += 2;
            }
            flag if flag.starts_with('-') => {
                idx += 1;
            }
            sub => return Some((sub, &args[idx + 1..])),
        }
    }
    None
}

pub(super) fn unwrap_command_program(words: &[String]) -> Option<(&str, &[String])> {
    let mut idx = 0;
    while idx < words.len() {
        let token = words[idx].as_str();
        // Skip leading `KEY=VALUE` environment assignments.
        if is_env_assignment_token(token) {
            idx += 1;
            continue;
        }
        let base = basename_of(token);
        match base {
            "command" | "builtin" | "exec" | "nohup" | "time" => {
                idx += 1;
                while idx < words.len() && words[idx].starts_with('-') {
                    idx += 1;
                }
            }
            "env" => {
                idx += 1;
                while idx < words.len() {
                    if matches!(
                        words[idx].as_str(),
                        "-u" | "--unset" | "-C" | "--chdir" | "-S"
                    ) {
                        idx += 2;
                    } else if words[idx].starts_with('-') || is_env_assignment_token(&words[idx]) {
                        idx += 1;
                    } else {
                        break;
                    }
                }
            }
            _ => return Some((base, &words[idx + 1..])),
        }
    }
    None
}

pub(super) fn is_env_assignment_token(token: &str) -> bool {
    let Some((key, _)) = token.split_once('=') else {
        return false;
    };
    !key.is_empty()
        && key
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
        && !key.as_bytes()[0].is_ascii_digit()
}

pub(super) fn basename_of(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

pub(super) fn bash_matches_restrict_pattern(cmd: &str, pattern: &str) -> bool {
    let trimmed = cmd.trim();
    if bash_single_matches_pattern(trimmed, pattern) {
        return true;
    }
    extract_shell_segments(trimmed)
        .into_iter()
        .any(|seg| bash_single_matches_pattern(&seg, pattern))
}

pub(super) fn bash_matches_allow_pattern(cmd: &str, pattern: &str) -> bool {
    let pattern_has_compound = has_unquoted_shell_compound_ops(pattern);
    if pattern_has_compound {
        return bash_single_matches_pattern(cmd.trim(), pattern);
    }

    // Fail closed on any unquoted compound operators, command substitutions, or non-/dev/null
    // redirections when the allow pattern itself is a simple command rule.
    let Some(cleaned) = strip_safe_dev_null_redirections(cmd) else {
        return false;
    };
    if has_unquoted_shell_compound_ops(&cleaned) || has_command_substitution(&cleaned) {
        return false;
    }
    bash_single_matches_pattern(cleaned.trim(), pattern)
}

fn bash_single_matches_pattern(cmd: &str, pattern: &str) -> bool {
    let cmd = cmd.trim();
    let pat = pattern.trim();
    if cmd.is_empty() || pat.is_empty() {
        return false;
    }
    // Legacy Claude Code `cmd:*` prefix syntax.
    if let Some(prefix) = pat.strip_suffix(":*") {
        let prefix = prefix.trim_end();
        return matches_word_boundary_prefix(cmd, prefix);
    }
    // Modern Claude Code `cmd *` prefix syntax (when there are no earlier `*` wildcards).
    if let Some(prefix) = pat.strip_suffix(" *")
        && !prefix.contains('*')
        && !prefix.contains('?')
    {
        return matches_word_boundary_prefix(cmd, prefix.trim_end());
    }
    wildcard_match(pat, cmd)
}

fn matches_word_boundary_prefix(text: &str, prefix: &str) -> bool {
    if prefix.is_empty() {
        return true;
    }
    if text == prefix {
        return true;
    }
    text.strip_prefix(prefix)
        .is_some_and(|rest| rest.starts_with(char::is_whitespace))
}

fn has_unquoted_shell_compound_ops(cmd: &str) -> bool {
    let bytes = cmd.as_bytes();
    let mut in_single = false;
    let mut in_double = false;
    let mut idx = 0;
    while idx < bytes.len() {
        let ch = bytes[idx];
        if in_single {
            if ch == b'\'' {
                in_single = false;
            }
            idx += 1;
        } else if in_double {
            if ch == b'\\' {
                idx += 2;
                continue;
            }
            if ch == b'"' {
                in_double = false;
            }
            idx += 1;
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
                    idx += 2;
                }
                b';' | b'|' | b'&' | b'<' | b'>' | b'\n' | b'\r' | b'\0' | b'`' => return true,
                b'$' if idx + 1 < bytes.len() && bytes[idx + 1] == b'(' => return true,
                _ => idx += 1,
            }
        }
    }
    in_single || in_double
}

pub(super) fn has_command_substitution(cmd: &str) -> bool {
    let bytes = cmd.as_bytes();
    let mut in_single = false;
    let mut in_double = false;
    let mut idx = 0;
    while idx < bytes.len() {
        let ch = bytes[idx];
        if in_single {
            if ch == b'\'' {
                in_single = false;
            }
            idx += 1;
        } else if in_double {
            if ch == b'\\' {
                idx = (idx + 2).min(bytes.len());
                continue;
            }
            if ch == b'"' {
                in_double = false;
                idx += 1;
                continue;
            }
            if ch == b'`' || (ch == b'$' && idx + 1 < bytes.len() && bytes[idx + 1] == b'(') {
                return true;
            }
            idx += 1;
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
                    idx = (idx + 2).min(bytes.len());
                }
                b'`' => return true,
                b'$' | b'<' | b'>' if idx + 1 < bytes.len() && bytes[idx + 1] == b'(' => {
                    return true;
                }
                _ => idx += 1,
            }
        }
    }
    false
}

/// Extracts every top-level command segment split on `&&`, `||`, `;`, `|`, `\n` plus any nested
/// `$(...)`, `` `...` ``, `<(...)`, or `>(...)` substitutions (for `deny`, `ask`, and high-risk inspection).
pub(super) fn extract_shell_segments(cmd: &str) -> Vec<String> {
    let mut results = Vec::new();
    let mut queue = vec![cmd.to_owned()];
    let mut visited = 0usize;
    while let Some(current) = queue.pop() {
        visited += 1;
        if visited > 64 {
            break;
        }
        for sub in extract_command_substitutions(&current) {
            queue.push(sub);
        }
        for part in split_shell_outside_quotes(&current, &["&&", "||", ";", "|", "\n"]) {
            let trimmed = part.trim();
            if !trimmed.is_empty() {
                results.push(trimmed.to_owned());
            }
        }
    }
    results
}

pub(super) fn split_shell_outside_quotes(cmd: &str, delimiters: &[&str]) -> Vec<String> {
    let bytes = cmd.as_bytes();
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut paren_depth = 0usize;
    let mut idx = 0usize;

    while idx < bytes.len() {
        let ch = bytes[idx];
        if in_single {
            if ch == b'\'' {
                in_single = false;
            }
            idx += 1;
        } else if in_double {
            if ch == b'\\' {
                idx = (idx + 2).min(bytes.len());
                continue;
            }
            if ch == b'"' {
                in_double = false;
            }
            idx += 1;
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
                    idx = (idx + 2).min(bytes.len());
                }
                b'(' => {
                    paren_depth += 1;
                    idx += 1;
                }
                b')' => {
                    paren_depth = paren_depth.saturating_sub(1);
                    idx += 1;
                }
                _ if paren_depth == 0 => {
                    let mut matched_len = None;
                    for delim in delimiters {
                        if cmd[idx..].starts_with(delim) {
                            // Do not split `||` when looking only for `|`.
                            if *delim == "|" && cmd[idx..].starts_with("||") {
                                continue;
                            }
                            matched_len = Some(delim.len());
                            break;
                        }
                    }
                    if let Some(dlen) = matched_len {
                        let piece = cmd[start..idx].trim();
                        if !piece.is_empty() {
                            parts.push(piece.to_owned());
                        }
                        idx += dlen;
                        start = idx;
                    } else {
                        idx += 1;
                    }
                }
                _ => idx += 1,
            }
        }
    }

    let tail = cmd[start..].trim();
    if !tail.is_empty() {
        parts.push(tail.to_owned());
    }
    parts
}

pub(super) fn extract_command_substitutions(cmd: &str) -> Vec<String> {
    let bytes = cmd.as_bytes();
    let mut found = Vec::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut idx = 0usize;

    while idx < bytes.len() {
        let ch = bytes[idx];
        if in_single {
            if ch == b'\'' {
                in_single = false;
            }
            idx += 1;
            continue;
        }
        if ch == b'\\' {
            idx = (idx + 2).min(bytes.len());
            continue;
        }
        if !in_double && ch == b'\'' {
            in_single = true;
            idx += 1;
            continue;
        }
        if ch == b'"' {
            in_double = !in_double;
            idx += 1;
            continue;
        }
        if (ch == b'$' || (!in_double && matches!(ch, b'<' | b'>')))
            && idx + 1 < bytes.len()
            && bytes[idx + 1] == b'('
        {
            let content_start = idx + 2;
            if let Some(end) = find_closing_paren(bytes, content_start, 0) {
                let inner = cmd[content_start..end].trim();
                if !inner.is_empty() {
                    found.push(inner.to_owned());
                }
                idx = end + 1;
            } else {
                idx += 2;
            }
            continue;
        }
        if ch == b'`' {
            let content_start = idx + 1;
            if let Some(end) = find_closing_backtick(bytes, content_start) {
                let inner = cmd[content_start..end].trim();
                if !inner.is_empty() {
                    found.push(inner.to_owned());
                }
                idx = end + 1;
            } else {
                idx += 1;
            }
            continue;
        }
        idx += 1;
    }

    found
}

fn find_closing_paren(bytes: &[u8], content_start: usize, depth: u8) -> Option<usize> {
    const MAX_PAREN_DEPTH: u8 = 32;
    if depth > MAX_PAREN_DEPTH {
        return None;
    }
    let mut in_single = false;
    let mut in_double = false;
    let mut j = content_start;
    while j < bytes.len() {
        let b = bytes[j];
        if in_single {
            if b == b'\'' {
                in_single = false;
            }
            j += 1;
            continue;
        }
        if b == b'\\' {
            j = (j + 2).min(bytes.len());
            continue;
        }
        if in_double {
            if b == b'"' {
                in_double = false;
                j += 1;
            } else if b == b'$' && j + 1 < bytes.len() && bytes[j + 1] == b'(' {
                let end = find_closing_paren(bytes, j + 2, depth + 1)?;
                j = end + 1;
            } else if b == b'`' {
                j = find_closing_backtick(bytes, j + 1).map_or(j + 1, |end| end + 1);
            } else {
                j += 1;
            }
            continue;
        }
        match b {
            b'\'' => {
                in_single = true;
                j += 1;
            }
            b'"' => {
                in_double = true;
                j += 1;
            }
            b'`' => {
                j = find_closing_backtick(bytes, j + 1).map_or(j + 1, |end| end + 1);
            }
            b'$' | b'<' | b'>' if j + 1 < bytes.len() && bytes[j + 1] == b'(' => {
                let end = find_closing_paren(bytes, j + 2, depth + 1)?;
                j = end + 1;
            }
            b'(' => {
                let end = find_closing_paren(bytes, j + 1, depth + 1)?;
                j = end + 1;
            }
            b')' => return Some(j),
            _ => j += 1,
        }
    }
    None
}

fn find_closing_backtick(bytes: &[u8], content_start: usize) -> Option<usize> {
    let mut j = content_start;
    while j < bytes.len() {
        if bytes[j] == b'\\' {
            j = (j + 2).min(bytes.len());
            continue;
        }
        if bytes[j] == b'`' {
            return Some(j);
        }
        j += 1;
    }
    None
}

pub(super) fn loose_shell_words(segment: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut chars = segment.chars();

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
                    if let Some(next) = chars.next() {
                        current.push(next);
                    }
                }
                other => current.push(other),
            }
        } else {
            match ch {
                ' ' | '\t' | '\n' | '\r' => {
                    if !current.is_empty() {
                        words.push(std::mem::take(&mut current));
                    }
                }
                '\'' => in_single = true,
                '"' => in_double = true,
                '\\' => {
                    if let Some(next) = chars.next() {
                        current.push(next);
                    }
                }
                other => current.push(other),
            }
        }
    }
    if !current.is_empty() {
        words.push(current);
    }
    words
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

pub(super) fn is_tail_follow_flag(arg: &str) -> bool {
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
    if let Some(after_merge) = rest.strip_prefix("2>&1") {
        if after_merge.is_empty() || after_merge.as_bytes()[0].is_ascii_whitespace() {
            return Some(start + 4);
        }
        return None;
    }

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

pub(super) fn tokenize_simple_shell_words(cmd: &str) -> Option<Vec<String>> {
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
