use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::shell_classifier::{
    basename_of, bash_matches_allow_pattern, bash_matches_restrict_pattern,
};

/// Orthogonal permission mode for verified Owner sessions in unattended daemon mode.
///
/// Modeled after Claude Code's permission modes and composed with declarative
/// `deny` > `ask` > `allow` [`PermissionRuleSet`] rules and permanent built-in high-risk
/// guardrails.
///
/// Security invariants that no mode may relax:
/// - Background wakes (`is_background_wake == true`) always hard-deny standing `schedule` mutations,
///   clamp [`OwnerPermissionMode::Bypass`] to [`OwnerPermissionMode::Auto`], and use conservative
///   [`OwnerPermissionMode::Default`] fallbacks for unallowlisted mutations.
/// - Explicit `deny` rules always win over `ask`, `allow`, built-in defaults, and `Bypass`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OwnerPermissionMode {
    /// Conservative baseline: read-only builtins, read-only MCP tools, safe read-only shell
    /// commands, isolated-worktree file edits & allowlisted build commands, and direct-owner
    /// schedule actions; other mutating/external calls defer for approval.
    Default,
    /// Auto-approves local file edits (`write`, `edit`, `hashline_edit`, `apply_patch`) outside
    /// sensitive credential paths, while still prompting on non-readonly `bash`, subagents, and
    /// external/mutating tools.
    #[serde(alias = "acceptEdits", alias = "accept_edits")]
    AcceptEdits,
    /// Recommended daemon default: auto-approves routine local development operations (file edits,
    /// routine local shell, subagents) on direct Owner turns while enforcing `deny`/`ask` rules,
    /// built-in high-risk guardrails (`rm -rf`, `git push`, `sudo`, credentials, `curl | sh`),
    /// and prompting on mutating external/MCP tools or `codemode`. Background wakes stay
    /// conservative (`Default` fallback).
    #[default]
    Auto,
    /// Strict read-only inspection mode: denies all mutating calls without prompting.
    Plan,
    /// Non-interactive fail-closed mode: any action not pre-authorized by rules or read-only
    /// defaults is denied instead of deferring for approval.
    #[serde(alias = "dontAsk", alias = "dont_ask")]
    DontAsk,
    /// Skips approval prompts on direct Owner turns (`!is_background_wake`) while still enforcing
    /// explicit `deny` rules and background-wake clamps.
    #[serde(
        alias = "bypassPermissions",
        alias = "bypass-permissions",
        alias = "bypass_permissions"
    )]
    Bypass,
}

impl OwnerPermissionMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::AcceptEdits => "accept-edits",
            Self::Auto => "auto",
            Self::Plan => "plan",
            Self::DontAsk => "dont-ask",
            Self::Bypass => "bypass",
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
            "default" => Ok(Self::Default),
            "accept-edits" | "accept_edits" | "acceptedits" => Ok(Self::AcceptEdits),
            "auto" => Ok(Self::Auto),
            "plan" => Ok(Self::Plan),
            "dont-ask" | "dont_ask" | "dontask" => Ok(Self::DontAsk),
            "bypass" | "bypass-permissions" | "bypass_permissions" | "bypasspermissions" => {
                Ok(Self::Bypass)
            }
            other => Err(format!(
                "invalid daemon permission mode `{other}`: expected `default`, `accept-edits`, `auto`, `plan`, `dont-ask`, or `bypass`"
            )),
        }
    }
}

/// Summary counts of configured declarative permission rules reported by `pi daemon status`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionRuleCounts {
    pub deny: usize,
    pub ask: usize,
    pub allow: usize,
}

impl PermissionRuleCounts {
    pub fn total(self) -> usize {
        self.deny + self.ask + self.allow
    }
}

/// Declarative tool permission rules evaluated strictly in `deny` > `ask` > `allow` order.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct PermissionRuleSet {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub deny: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub ask: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub allow: Vec<String>,
}

impl PermissionRuleSet {
    pub fn is_empty(&self) -> bool {
        self.deny.is_empty() && self.ask.is_empty() && self.allow.is_empty()
    }

    pub fn counts(&self) -> PermissionRuleCounts {
        PermissionRuleCounts {
            deny: self.deny.len(),
            ask: self.ask.len(),
            allow: self.allow.len(),
        }
    }

    /// Appends a rule to `allow` if not already present (after trimming). Returns `true` if added.
    pub fn add_allow_rule(&mut self, rule: impl Into<String>) -> bool {
        let trimmed = rule.into().trim().to_owned();
        if trimmed.is_empty() || self.allow.iter().any(|existing| existing.trim() == trimmed) {
            return false;
        }
        self.allow.push(trimmed);
        true
    }

    /// Returns the first matching rule string in `deny`, if any.
    pub fn match_deny(&self, tool_name: &str, canonical_args: &Value) -> Option<&str> {
        self.deny.iter().map(String::as_str).find(|raw| {
            PermissionRule::parse(raw).is_some_and(|rule| {
                rule.matches(tool_name, canonical_args, RuleMatchMode::Restrict)
            })
        })
    }

    /// Returns the first matching rule string in `ask`, if any.
    pub fn match_ask(&self, tool_name: &str, canonical_args: &Value) -> Option<&str> {
        self.ask.iter().map(String::as_str).find(|raw| {
            PermissionRule::parse(raw).is_some_and(|rule| {
                rule.matches(tool_name, canonical_args, RuleMatchMode::Restrict)
            })
        })
    }

    /// Returns the first matching rule string in `allow`, if any.
    pub fn match_allow(&self, tool_name: &str, canonical_args: &Value) -> Option<&str> {
        self.allow.iter().map(String::as_str).find(|raw| {
            PermissionRule::parse(raw)
                .is_some_and(|rule| rule.matches(tool_name, canonical_args, RuleMatchMode::Allow))
        })
    }
}

/// Complete live permission configuration shared between host reload, `ApprovalService` rule
/// persistence, and [`crate::ApprovalGatePlugin`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct PermissionConfig {
    pub mode: OwnerPermissionMode,
    #[serde(flatten)]
    pub rules: PermissionRuleSet,
}

impl PermissionConfig {
    pub fn new(mode: OwnerPermissionMode, rules: PermissionRuleSet) -> Self {
        Self { mode, rules }
    }
}

/// Evaluation polarity for [`PermissionRule::matches`].
///
/// - [`RuleMatchMode::Restrict`] (`deny` / `ask`) inspects both full commands and every
///   compound sub-segment (`&&`, `||`, `;`, `|`, `$(...)`, backticks) so compound commands
///   cannot bypass restrictions.
/// - [`RuleMatchMode::Allow`] fails closed on unquoted compound shell operators, command
///   substitutions, and non-`/dev/null` redirections unless explicitly present in the rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RuleMatchMode {
    Restrict,
    Allow,
}

/// Parsed Claude Code-compatible permission rule such as `Bash(cargo test *)`, `Read(.env)`,
/// `Edit(src/**)`, `SpawnAgent(scout)`, or `mcp__argos__*`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionRule {
    pub tool_pattern: String,
    pub specifier: Option<String>,
}

impl PermissionRule {
    pub fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Some(open) = trimmed.find('(') {
            if !trimmed.ends_with(')') || open == 0 {
                return None;
            }
            let tool_part = trimmed[..open].trim();
            if tool_part.is_empty() {
                return None;
            }
            let spec_part = trimmed[open + 1..trimmed.len() - 1].trim();
            let specifier = if spec_part.is_empty() || spec_part == "*" {
                None
            } else {
                Some(spec_part.to_owned())
            };
            Some(Self {
                tool_pattern: canonicalize_rule_tool_name(tool_part),
                specifier,
            })
        } else {
            Some(Self {
                tool_pattern: canonicalize_rule_tool_name(trimmed),
                specifier: None,
            })
        }
    }

    fn matches(&self, tool_name: &str, canonical_args: &Value, mode: RuleMatchMode) -> bool {
        let canonical_tool = canonicalize_rule_tool_name(tool_name);
        if !wildcard_match(&self.tool_pattern, &canonical_tool) {
            return false;
        }
        let Some(ref spec) = self.specifier else {
            return true;
        };

        match canonical_tool.as_str() {
            "bash" => {
                let Some(cmd) = canonical_args.get("command").and_then(Value::as_str) else {
                    return false;
                };
                match mode {
                    RuleMatchMode::Restrict => bash_matches_restrict_pattern(cmd, spec),
                    RuleMatchMode::Allow => bash_matches_allow_pattern(cmd, spec),
                }
            }
            "read" | "write" | "edit" | "hashline_edit" | "apply_patch" | "ls" | "find"
            | "grep" => {
                let paths = extract_file_paths(canonical_tool.as_str(), canonical_args);
                if paths.is_empty() {
                    return false;
                }
                match mode {
                    RuleMatchMode::Restrict => paths.iter().any(|p| path_glob_matches(spec, p)),
                    RuleMatchMode::Allow => paths.iter().all(|p| path_glob_matches(spec, p)),
                }
            }
            "schedule" => canonical_args
                .get("action")
                .and_then(Value::as_str)
                .is_some_and(|action| wildcard_match(spec, action.trim())),
            "spawn_agent" => canonical_args
                .get("agent")
                .or_else(|| canonical_args.get("name"))
                .or_else(|| canonical_args.get("role"))
                .and_then(Value::as_str)
                .is_some_and(|agent| wildcard_match(spec, agent.trim())),
            _ => {
                let rendered = canonical_json_string(canonical_args);
                wildcard_match(spec, &rendered)
            }
        }
    }
}

pub(super) fn canonicalize_rule_tool_name(raw: &str) -> String {
    let trimmed = raw.trim();
    match trimmed.to_ascii_lowercase().as_str() {
        "bash" => "bash".to_owned(),
        "read" => "read".to_owned(),
        "write" => "write".to_owned(),
        "edit" => "edit".to_owned(),
        "hashline_edit" | "hashlineedit" => "hashline_edit".to_owned(),
        "apply_patch" | "applypatch" => "apply_patch".to_owned(),
        "grep" => "grep".to_owned(),
        "find" | "glob" => "find".to_owned(),
        "ls" => "ls".to_owned(),
        "agent" | "spawn_agent" | "spawnagent" => "spawn_agent".to_owned(),
        "schedule" => "schedule".to_owned(),
        "codemode" => "codemode".to_owned(),
        _ => trimmed.to_owned(),
    }
}

pub(super) fn extract_file_paths(tool: &str, canonical_args: &Value) -> Vec<String> {
    let mut paths = Vec::new();
    for key in ["path", "file_path", "file", "dir", "directory", "target"] {
        if let Some(p) = canonical_args.get(key).and_then(Value::as_str) {
            let trimmed = p.trim();
            if !trimmed.is_empty() {
                paths.push(trimmed.to_owned());
            }
        }
    }
    if tool == "apply_patch"
        && let Some(patch_text) = canonical_args
            .get("patch")
            .or_else(|| canonical_args.get("input"))
            .and_then(Value::as_str)
    {
        for line in patch_text.lines() {
            let trimmed = line.trim();
            for prefix in [
                "*** Update File:",
                "*** Add File:",
                "*** Delete File:",
                "*** Move to:",
            ] {
                if let Some(rest) = trimmed.strip_prefix(prefix) {
                    let candidate = rest.trim();
                    if !candidate.is_empty() {
                        paths.push(candidate.to_owned());
                    }
                }
            }
        }
    }
    paths
}

pub(super) fn normalize_path_for_match(raw: &str) -> String {
    let replaced = raw.trim().replace('\\', "/");
    let stripped = replaced.strip_prefix("./").unwrap_or(&replaced);
    stripped.to_owned()
}

fn expand_tilde_if_home(path: &str) -> Option<String> {
    let home = std::env::var_os("HOME")?;
    let home_str = home.to_string_lossy();
    let home_norm = home_str.trim_end_matches('/');
    if path == "~" {
        Some(home_norm.to_owned())
    } else {
        path.strip_prefix("~/")
            .map(|rest| format!("{home_norm}/{rest}"))
    }
}

fn path_glob_matches(pattern: &str, candidate: &str) -> bool {
    let pat_norm = normalize_path_for_match(pattern);
    let cand_norm = normalize_path_for_match(candidate);

    if !pat_norm.contains('/') {
        let base = basename_of(&cand_norm);
        if wildcard_match(&pat_norm, &cand_norm) || wildcard_match(&pat_norm, base) {
            return true;
        }
    }

    if path_segments_glob_match(&pat_norm, &cand_norm) {
        return true;
    }

    // Match after expanding `~/` against `$HOME` on either side so `~/.ssh/*` matches
    // `/Users/alice/.ssh/id_rsa` and vice versa.
    let pat_expanded = expand_tilde_if_home(&pat_norm).unwrap_or_else(|| pat_norm.clone());
    let cand_expanded = expand_tilde_if_home(&cand_norm).unwrap_or_else(|| cand_norm.clone());
    path_segments_glob_match(&pat_expanded, &cand_expanded)
}

fn path_segments_glob_match(pattern: &str, path: &str) -> bool {
    let pat_segs: Vec<&str> = pattern.split('/').filter(|s| !s.is_empty()).collect();
    let path_segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if pattern.starts_with('/') != path.starts_with('/')
        && !pattern.starts_with("**/")
        && pattern.starts_with('/')
    {
        return false;
    }
    let m = pat_segs.len();
    let n = path_segs.len();
    let mut dp = vec![vec![false; n + 1]; m + 1];
    dp[0][0] = true;
    for i in 1..=m {
        if pat_segs[i - 1] == "**" {
            dp[i][0] = dp[i - 1][0];
        }
    }
    for i in 1..=m {
        for j in 1..=n {
            if pat_segs[i - 1] == "**" {
                dp[i][j] = dp[i - 1][j] || dp[i][j - 1];
            } else if wildcard_match(pat_segs[i - 1], path_segs[j - 1]) {
                dp[i][j] = dp[i - 1][j - 1];
            }
        }
    }
    dp[m][n]
}

/// Linear-time glob matcher supporting `*` (0+ chars) and `?` (1 char).
pub(super) fn wildcard_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_idx: Option<usize> = None;
    let mut match_ti = 0usize;

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_idx = Some(pi);
            match_ti = ti;
            pi += 1;
        } else if let Some(si) = star_idx {
            pi = si + 1;
            match_ti += 1;
            ti = match_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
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
