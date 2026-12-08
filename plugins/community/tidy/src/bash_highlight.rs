//! Custom bash/shell syntax highlighter matching `Andy8647/pi-tidy` (`tools/bash-highlight.ts`).
//!
//! Purely semantic — emits [`pi_plugin::ViewSpan`]s using theme tokens (`syntaxKeyword`,
//! `syntaxFunction`, `syntaxType`, `syntaxString`, `syntaxVariable`, `syntaxOperator`,
//! `syntaxComment`, `syntaxNumber`, `toolOutput`) without emitting ANSI escapes.

use pi_plugin::{SemanticColor, ViewSpan, ViewStyle};

/// Matches Pi's `COLLAPSED_ARGS_CHARS` so collapsed bash headers match every other tool.
pub const COLLAPSED_COMMAND_CHARS: usize = 100;
const MAX_PAYLOAD_DEPTH: usize = 3;

const SHELL_KEYWORDS: &[&str] = &[
    "if", "then", "else", "elif", "fi", "for", "while", "until", "do", "done", "case", "esac",
    "in", "function", "select", "time", "coproc", "{", "}", "!",
];

const SHELL_NAMES: &[&str] = &["bash", "sh", "zsh", "dash", "ksh", "mksh", "fish"];

#[derive(Clone, Copy)]
enum RunnerKind {
    Shell,
    Program(&'static str),
}

impl RunnerKind {
    fn takes_program(self, word: &str) -> bool {
        match self {
            Self::Shell => is_shell_command_flag(word),
            Self::Program("python") => word == "-c",
            Self::Program("javascript") => matches!(word, "-e" | "--eval" | "-p" | "--print"),
            Self::Program("typescript") => matches!(word, "-e" | "--eval"),
            Self::Program("ruby") | Self::Program("lua") => word == "-e",
            Self::Program("perl") => matches!(word, "-e" | "-E"),
            Self::Program("php") => word == "-r",
            Self::Program(_) => false,
        }
    }
}

fn is_shell_command_flag(word: &str) -> bool {
    let Some(rest) = word.strip_prefix('-') else {
        return false;
    };
    !rest.is_empty()
        && rest.bytes().all(|b| b.is_ascii_alphabetic())
        && rest.bytes().any(|b| b == b'c')
}

fn is_versioned_python(base: &str) -> bool {
    let rest = base
        .strip_prefix("python")
        .or_else(|| base.strip_prefix("pypy"));
    let Some(rest) = rest else {
        return false;
    };
    if rest.is_empty() {
        return false;
    }
    let mut parts = rest.split('.');
    let Some(major) = parts.next() else {
        return false;
    };
    if major.is_empty() || !major.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    match parts.next() {
        None => true,
        Some(minor) => {
            !minor.is_empty() && minor.bytes().all(|b| b.is_ascii_digit()) && parts.next().is_none()
        }
    }
}

fn runner_for(word: &str) -> Option<RunnerKind> {
    let base = word.rsplit('/').next().unwrap_or(word);
    if SHELL_NAMES.contains(&base) {
        return Some(RunnerKind::Shell);
    }
    match base {
        "python" | "python2" | "python3" | "pypy" | "pypy3" => Some(RunnerKind::Program("python")),
        "node" | "nodejs" => Some(RunnerKind::Program("javascript")),
        "bun" | "deno" | "tsx" => Some(RunnerKind::Program("typescript")),
        "ruby" => Some(RunnerKind::Program("ruby")),
        "perl" => Some(RunnerKind::Program("perl")),
        "php" => Some(RunnerKind::Program("php")),
        "lua" | "luajit" => Some(RunnerKind::Program("lua")),
        _ if is_versioned_python(base) => Some(RunnerKind::Program("python")),
        _ => None,
    }
}

/// Collapsed single-line representation of a possibly multi-line shell command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CollapsedCommand {
    pub head: String,
    pub hidden_lines: usize,
    pub truncated_chars: bool,
}

/// Reduces a possibly multi-line command to the first line capped at `max_chars` characters.
pub fn collapse_bash_command(command: &str, max_chars: usize) -> CollapsedCommand {
    let mut lines = command.split('\n');
    let first = lines.next().unwrap_or("").trim_end();
    let hidden_lines = lines.count();
    let char_count = first.chars().count();
    if char_count > max_chars {
        let take = max_chars.saturating_sub(1);
        let prefix: String = first.chars().take(take).collect();
        CollapsedCommand {
            head: format!("{prefix}…"),
            hidden_lines,
            truncated_chars: true,
        }
    } else {
        CollapsedCommand {
            head: first.to_string(),
            hidden_lines,
            truncated_chars: false,
        }
    }
}

/// Tokenizes a shell command into styled [`ViewSpan`]s (preserving newlines inside span text).
pub fn highlight_bash_spans(command: &str) -> Vec<ViewSpan> {
    let mut out = Vec::new();
    highlight_shell(command, 0, &mut out);
    merge_adjacent_spans(out)
}

/// Splits [`highlight_bash_spans`] into per-line `Vec<ViewSpan>` suitable for multi-line `ViewBlock::Line`.
pub fn highlight_bash_lines(command: &str) -> Vec<Vec<ViewSpan>> {
    let spans = highlight_bash_spans(command);
    let mut lines: Vec<Vec<ViewSpan>> = vec![Vec::new()];
    for span in spans {
        if !span.text.contains('\n') {
            lines.last_mut().unwrap().push(span);
            continue;
        }
        let mut first = true;
        for part in span.text.split('\n') {
            if !first {
                lines.push(Vec::new());
            }
            first = false;
            if !part.is_empty() {
                lines
                    .last_mut()
                    .unwrap()
                    .push(ViewSpan::styled(part.to_string(), span.style.clone()));
            }
        }
    }
    lines
}

fn push_span(out: &mut Vec<ViewSpan>, text: &str, color: Option<SemanticColor>) {
    if text.is_empty() {
        return;
    }
    match color {
        Some(sem) => out.push(ViewSpan::styled(text.to_string(), ViewStyle::semantic(sem))),
        None => out.push(ViewSpan::raw(text.to_string())),
    }
}

fn merge_adjacent_spans(spans: Vec<ViewSpan>) -> Vec<ViewSpan> {
    let mut merged: Vec<ViewSpan> = Vec::with_capacity(spans.len());
    for span in spans {
        if let Some(last) = merged.last_mut()
            && last.style == span.style
        {
            last.text.push_str(&span.text);
            continue;
        }
        merged.push(span);
    }
    merged
}

fn is_word_break(ch: char) -> bool {
    ch.is_whitespace()
        || matches!(
            ch,
            '\'' | '"' | '`' | '$' | '|' | '&' | ';' | '<' | '>' | '(' | ')'
        )
}

struct HeredocBody<'a> {
    text: &'a str,
    terminator: &'a str,
    end: usize,
}

fn read_heredoc<'a>(
    command: &'a str,
    start: usize,
    delimiter: &str,
    strip_tabs: bool,
) -> Option<HeredocBody<'a>> {
    if delimiter.is_empty() {
        return None;
    }
    let mut line_start = start;
    loop {
        let rest = &command[line_start..];
        let nl = rest.find('\n');
        let line_end = nl.map_or(command.len(), |pos| line_start + pos);
        let line = &command[line_start..line_end];
        let candidate = if strip_tabs {
            line.trim_start_matches('\t')
        } else {
            line
        };
        if candidate == delimiter {
            return Some(HeredocBody {
                text: &command[start..line_start],
                terminator: line,
                end: nl.map_or(command.len(), |_| line_end + 1),
            });
        }
        nl?;
        line_start = line_end + 1;
    }
}

fn push_program(text: &str, language: Option<RunnerKind>, depth: usize, out: &mut Vec<ViewSpan>) {
    if text.is_empty() {
        return;
    }
    match language {
        Some(RunnerKind::Shell) => {
            if depth < MAX_PAYLOAD_DEPTH {
                highlight_shell(text, depth + 1, out);
            } else {
                push_span(out, text, None);
            }
        }
        Some(RunnerKind::Program(lang)) => {
            highlight_embedded_program(text, lang, out);
        }
        None => push_span(out, text, None),
    }
}

/// Lightweight deterministic syntax highlighter for embedded interpreter payloads (`python -c`,
/// `node -e`, `ruby -e`, etc.) using the exact same `Syntax*` semantic tokens.
fn highlight_embedded_program(text: &str, lang: &str, out: &mut Vec<ViewSpan>) {
    let keywords: &[&str] = match lang {
        "python" => &[
            "def", "class", "import", "from", "as", "return", "if", "elif", "else", "for", "in",
            "while", "try", "except", "finally", "with", "yield", "lambda", "and", "or", "not",
            "is", "None", "True", "False", "pass", "break", "continue", "raise", "async", "await",
        ],
        "javascript" | "typescript" => &[
            "const",
            "let",
            "var",
            "function",
            "return",
            "if",
            "else",
            "for",
            "of",
            "in",
            "while",
            "try",
            "catch",
            "finally",
            "import",
            "export",
            "from",
            "default",
            "class",
            "new",
            "async",
            "await",
            "true",
            "false",
            "null",
            "undefined",
            "throw",
            "type",
            "interface",
        ],
        "ruby" => &[
            "def", "end", "class", "module", "if", "elsif", "else", "unless", "do", "while",
            "until", "for", "in", "return", "yield", "require", "true", "false", "nil",
        ],
        "perl" => &[
            "my", "our", "sub", "if", "elsif", "else", "for", "foreach", "while", "use", "return",
        ],
        "php" => &[
            "function", "return", "if", "else", "foreach", "for", "while", "echo", "new", "true",
            "false", "null",
        ],
        "lua" => &[
            "local", "function", "end", "if", "then", "elseif", "else", "for", "in", "do", "while",
            "return", "true", "false", "nil",
        ],
        _ => &[],
    };
    let line_comment = match lang {
        "javascript" | "typescript" | "php" => "//",
        "lua" => "--",
        _ => "#",
    };
    let bytes = text.as_bytes();
    let n = bytes.len();
    let mut i = 0;
    while i < n {
        if text[i..].starts_with(line_comment) {
            let end = text[i..].find('\n').map_or(n, |p| i + p);
            push_span(out, &text[i..end], Some(SemanticColor::SyntaxComment));
            i = end;
            continue;
        }
        let b = bytes[i];
        if b == b'\'' || b == b'"' {
            let quote = b;
            let mut j = i + 1;
            while j < n {
                if bytes[j] == b'\\' && j + 1 < n {
                    j += 2;
                    continue;
                }
                if bytes[j] == quote {
                    j += 1;
                    break;
                }
                j += 1;
            }
            push_span(out, &text[i..j], Some(SemanticColor::SyntaxString));
            i = j;
            continue;
        }
        if b.is_ascii_digit() {
            let mut j = i + 1;
            while j < n && (bytes[j].is_ascii_digit() || bytes[j] == b'.') {
                j += 1;
            }
            push_span(out, &text[i..j], Some(SemanticColor::SyntaxNumber));
            i = j;
            continue;
        }
        if b.is_ascii_alphabetic() || b == b'_' {
            let mut j = i + 1;
            while j < n && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
                j += 1;
            }
            let word = &text[i..j];
            if keywords.contains(&word) {
                push_span(out, word, Some(SemanticColor::SyntaxKeyword));
            } else if j < n && bytes[j] == b'(' {
                push_span(out, word, Some(SemanticColor::SyntaxFunction));
            } else {
                push_span(out, word, None);
            }
            i = j;
            continue;
        }
        let ch = text[i..].chars().next().unwrap();
        let next = i + ch.len_utf8();
        push_span(out, &text[i..next], None);
        i = next;
    }
}

fn match_shell_variable(slice: &str) -> Option<usize> {
    let rest = slice.strip_prefix('$')?;
    let bytes = rest.as_bytes();
    let first = *bytes.first()?;
    if first == b'(' {
        let close = rest.find(')')?;
        return Some(1 + close + 1);
    }
    if first == b'{' {
        let close = rest.find('}')?;
        return Some(1 + close + 1);
    }
    if first.is_ascii_alphabetic() || first == b'_' {
        let mut len = 1;
        while len < bytes.len() && (bytes[len].is_ascii_alphanumeric() || bytes[len] == b'_') {
            len += 1;
        }
        return Some(1 + len);
    }
    if matches!(
        first,
        b'0'..=b'9' | b'@' | b'#' | b'?' | b'$' | b'!' | b'*' | b'_' | b'-'
    ) {
        return Some(2);
    }
    None
}

fn is_env_assignment(word: &str) -> Option<usize> {
    let eq = word.find('=')?;
    if eq == 0 {
        return None;
    }
    let name = &word[..eq];
    let bytes = name.as_bytes();
    if !(bytes[0].is_ascii_alphabetic() || bytes[0] == b'_') {
        return None;
    }
    if bytes[1..]
        .iter()
        .all(|&b| b.is_ascii_alphanumeric() || b == b'_')
    {
        Some(eq)
    } else {
        None
    }
}

fn is_flag_word(word: &str) -> bool {
    if word == "-" {
        return false;
    }
    let rest = word
        .strip_prefix("--")
        .or_else(|| word.strip_prefix('-'))
        .unwrap_or("");
    let flag_part = rest.split('=').next().unwrap_or("");
    let Some(first) = flag_part.as_bytes().first() else {
        return false;
    };
    first.is_ascii_alphanumeric()
        && flag_part
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

fn is_number_word(word: &str) -> bool {
    if word.is_empty() {
        return false;
    }
    let mut parts = word.split('.');
    let Some(int_part) = parts.next() else {
        return false;
    };
    if int_part.is_empty() || !int_part.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    match parts.next() {
        None => true,
        Some(frac) => {
            !frac.is_empty() && frac.bytes().all(|b| b.is_ascii_digit()) && parts.next().is_none()
        }
    }
}

fn highlight_shell(command: &str, depth: usize, out: &mut Vec<ViewSpan>) {
    let bytes = command.as_bytes();
    let n = command.len();
    let mut i = 0usize;
    let mut expect_cmd = true;
    let mut named: Option<RunnerKind> = None;
    let mut program_next: Option<RunnerKind> = None;
    let mut delimiter_next = false;
    let mut strip_tabs = false;
    let mut heredoc: Option<(String, Option<RunnerKind>)> = None;

    while i < n {
        let ch = command[i..].chars().next().unwrap();

        if ch == ' ' || ch == '\t' {
            push_span(out, &command[i..i + 1], None);
            i += 1;
            continue;
        }
        if ch == '\n' {
            push_span(out, "\n", None);
            i += 1;
            if let Some((delim, lang)) = heredoc.take() {
                if let Some(body) = read_heredoc(command, i, &delim, strip_tabs) {
                    push_program(body.text, lang, depth, out);
                    push_span(out, body.terminator, Some(SemanticColor::ToolOutput));
                    i = body.end;
                }
                strip_tabs = false;
            }
            expect_cmd = true;
            named = None;
            program_next = None;
            delimiter_next = false;
            continue;
        }

        // Comment only at word start.
        if ch == '#' && (i == 0 || matches!(bytes[i - 1], b' ' | b'\t' | b'\n')) {
            let end = command[i..].find('\n').map_or(n, |p| i + p);
            push_span(out, &command[i..end], Some(SemanticColor::SyntaxComment));
            i = end;
            continue;
        }

        let program = program_next.take();
        let delimiter = delimiter_next;
        delimiter_next = false;

        let slice = &command[i..];

        // Operators (longest first).
        if slice.starts_with("2>&1") || slice.starts_with("1>&2") {
            push_span(out, &slice[..4], Some(SemanticColor::SyntaxOperator));
            i += 4;
            continue;
        }
        if slice.starts_with("&>>") || slice.starts_with("<<<") {
            push_span(out, &slice[..3], Some(SemanticColor::SyntaxOperator));
            i += 3;
            continue;
        }
        if slice.starts_with("<<-") {
            push_span(out, "<<-", Some(SemanticColor::SyntaxOperator));
            i += 3;
            delimiter_next = true;
            strip_tabs = true;
            continue;
        }
        if slice.starts_with("&&") || slice.starts_with("||") {
            push_span(out, &slice[..2], Some(SemanticColor::SyntaxOperator));
            i += 2;
            expect_cmd = true;
            continue;
        }
        if slice.starts_with("<<") {
            push_span(out, "<<", Some(SemanticColor::SyntaxOperator));
            i += 2;
            delimiter_next = true;
            continue;
        }
        if slice.starts_with(">>")
            || slice.starts_with("2>")
            || slice.starts_with(">&")
            || slice.starts_with("<&")
            || slice.starts_with("&>")
        {
            push_span(out, &slice[..2], Some(SemanticColor::SyntaxOperator));
            i += 2;
            continue;
        }
        if matches!(ch, '|' | ';' | '&' | '(') {
            push_span(out, &command[i..i + 1], Some(SemanticColor::SyntaxOperator));
            i += 1;
            expect_cmd = true;
            continue;
        }
        if matches!(ch, '>' | '<') {
            push_span(out, &command[i..i + 1], Some(SemanticColor::SyntaxOperator));
            i += 1;
            continue;
        }
        if ch == ')' {
            push_span(out, ")", Some(SemanticColor::SyntaxOperator));
            i += 1;
            expect_cmd = false;
            continue;
        }

        // Single-quoted string.
        if ch == '\'' {
            let close = command[i + 1..].find('\'').map(|p| i + 1 + p);
            let end = close.map_or(n, |q| q + 1);
            if let Some(q) = close {
                let inner = &command[i + 1..q];
                if delimiter {
                    heredoc = Some((inner.to_string(), named));
                }
                if let Some(prog_lang) = program {
                    push_span(out, "'", Some(SemanticColor::SyntaxString));
                    push_program(inner, Some(prog_lang), depth, out);
                    push_span(out, "'", Some(SemanticColor::SyntaxString));
                    i = end;
                    continue;
                }
            }
            push_span(out, &command[i..end], Some(SemanticColor::SyntaxString));
            i = end;
            continue;
        }

        // Double-quoted string (escape-aware).
        if ch == '"' {
            let mut j = i + 1;
            let mut closes = false;
            while j < n {
                if bytes[j] == b'\\' {
                    j = (j + 2).min(n);
                    continue;
                }
                if bytes[j] == b'"' {
                    closes = true;
                    break;
                }
                j += 1;
            }
            let end = if closes { j + 1 } else { n };
            let inner = &command[i + 1..if closes { j } else { n }];
            if closes && delimiter {
                heredoc = Some((inner.to_string(), named));
            }
            if closes && let Some(prog_lang) = program {
                push_span(out, "\"", Some(SemanticColor::SyntaxString));
                push_program(inner, Some(prog_lang), depth, out);
                push_span(out, "\"", Some(SemanticColor::SyntaxString));
                i = end;
                continue;
            }
            push_span(out, &command[i..end], Some(SemanticColor::SyntaxString));
            i = end;
            continue;
        }

        // Backtick substitution.
        if ch == '`' {
            let end = command[i + 1..].find('`').map_or(n, |p| i + 1 + p + 1);
            push_span(out, &command[i..end], Some(SemanticColor::SyntaxString));
            i = end;
            continue;
        }

        // Variable: $VAR ${VAR} $1 $@ $? $(...)
        if ch == '$' {
            if let Some(len) = match_shell_variable(slice) {
                push_span(out, &slice[..len], Some(SemanticColor::SyntaxVariable));
                i += len;
            } else {
                push_span(out, "$", None);
                i += 1;
            }
            continue;
        }

        // Word.
        let mut j = i;
        while j < n {
            let c = command[j..].chars().next().unwrap();
            if is_word_break(c) {
                break;
            }
            j += c.len_utf8();
        }
        if j == i {
            let next = i + ch.len_utf8();
            push_span(out, &command[i..next], None);
            i = next;
            continue;
        }
        let word = &command[i..j];
        i = j;

        if delimiter {
            push_span(out, word, Some(SemanticColor::ToolOutput));
            heredoc = Some((word.to_string(), named));
            continue;
        }

        if let Some(runner) = runner_for(word) {
            named = Some(runner);
        } else if named.is_some_and(|r| r.takes_program(word)) {
            program_next = named.take();
        } else if !word.starts_with('-') {
            named = None;
        }

        // Assignment prefix in command position: VAR=value
        if expect_cmd && let Some(eq) = is_env_assignment(word) {
            push_span(out, &word[..eq], Some(SemanticColor::SyntaxVariable));
            push_span(out, "=", Some(SemanticColor::SyntaxOperator));
            push_span(out, &word[eq + 1..], Some(SemanticColor::ToolOutput));
            continue;
        }

        if expect_cmd {
            let color = if SHELL_KEYWORDS.contains(&word) {
                SemanticColor::SyntaxKeyword
            } else {
                SemanticColor::SyntaxFunction
            };
            push_span(out, word, Some(color));
            expect_cmd = false;
            continue;
        }

        // Flags: -x -abc --long --key=value
        if is_flag_word(word) {
            if let Some(eq) = word.find('=') {
                push_span(out, &word[..eq], Some(SemanticColor::SyntaxType));
                push_span(out, "=", Some(SemanticColor::SyntaxOperator));
                push_span(out, &word[eq + 1..], Some(SemanticColor::ToolOutput));
            } else {
                push_span(out, word, Some(SemanticColor::SyntaxType));
            }
            continue;
        }

        // Numbers
        if is_number_word(word) {
            push_span(out, word, Some(SemanticColor::SyntaxNumber));
            continue;
        }

        push_span(out, word, Some(SemanticColor::ToolOutput));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pi_plugin::StyleColor;

    fn span_colors(cmd: &str) -> Vec<(&str, Option<SemanticColor>)> {
        // helper using owned output
        let _ = cmd;
        Vec::new()
    }

    #[test]
    fn highlights_commands_flags_env_strings_vars_operators_and_comments() {
        let spans = highlight_bash_spans("FOO=bar cargo test --jobs=4 $HOME && echo 'ok' # note");
        let find = |needle: &str| {
            spans
                .iter()
                .find(|s| s.text == needle)
                .and_then(|s| match &s.style.fg {
                    Some(StyleColor::Semantic { color }) => Some(*color),
                    _ => None,
                })
        };
        assert_eq!(find("FOO"), Some(SemanticColor::SyntaxVariable));
        assert_eq!(find("cargo"), Some(SemanticColor::SyntaxFunction));
        assert_eq!(find("--jobs"), Some(SemanticColor::SyntaxType));
        assert_eq!(find("$HOME"), Some(SemanticColor::SyntaxVariable));
        assert_eq!(find("&&"), Some(SemanticColor::SyntaxOperator));
        assert_eq!(find("'ok'"), Some(SemanticColor::SyntaxString));
        assert_eq!(find("# note"), Some(SemanticColor::SyntaxComment));
    }

    #[test]
    fn handles_mid_word_hash_without_spinning_and_recursively_highlights_bash_c() {
        let mid_hash = highlight_bash_spans("echo a#b fill:#242f60");
        let joined: String = mid_hash.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(joined, "echo a#b fill:#242f60");

        let nested = highlight_bash_spans("bash -lc 'if true; then echo 42; fi'");
        assert!(nested.iter().any(|s| s.text == "if"
            && s.style.fg == Some(StyleColor::semantic(SemanticColor::SyntaxKeyword))));
        assert!(nested.iter().any(|s| s.text == "42"
            && s.style.fg == Some(StyleColor::semantic(SemanticColor::SyntaxNumber))));
    }

    #[test]
    fn highlights_python_heredoc_and_collapses_multiline_commands() {
        let cmd = "python3 - <<'PY'\ndef f():\n    return 1\nPY";
        let spans = highlight_bash_spans(cmd);
        assert!(spans.iter().any(|s| s.text == "def"
            && s.style.fg == Some(StyleColor::semantic(SemanticColor::SyntaxKeyword))));
        let collapsed = collapse_bash_command(cmd, 100);
        assert_eq!(collapsed.head, "python3 - <<'PY'");
        assert_eq!(collapsed.hidden_lines, 3);
        assert!(!collapsed.truncated_chars);
        let _ = span_colors;
    }
}
