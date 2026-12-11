use std::collections::BTreeSet;
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::home_guard::{
    is_mutating_file_tool, is_personal_notes_file_call, tool_mutates_daemon_instructions,
    tool_targets_instructions_md_stateless,
};
use super::rules::{
    OwnerPermissionMode, PermissionConfig, PermissionRuleSet, canonicalize_rule_tool_name,
    extract_file_paths, normalize_path_for_match,
};
use super::shell_classifier::{
    basename_of, extract_git_subcommand, extract_shell_segments, is_safe_readonly_shell_command,
    loose_shell_words, matches_allowlisted_build_command, split_shell_outside_quotes,
    suggest_safe_bash_allow_rule, unwrap_command_program,
};
use crate::{AccessProfile, DaemonHomeMemory};

/// Optional pluggable risk classifier invoked in [`OwnerPermissionMode::Auto`] for direct Owner
/// turns after explicit `deny`/`ask`/`allow` rules and built-in deterministic high-risk guardrails.
///
/// Returning `Some(decision)` overrides the default mode fallback; returning `None` falls through
/// to the built-in `Auto` mode decision.
pub trait RiskClassifier: Send + Sync {
    fn classify(
        &self,
        profile: &AccessProfile,
        tool_name: &str,
        canonical_args: &Value,
    ) -> Option<PolicyDecision>;
}

/// Outcome of [`UnattendedPolicy::evaluate`] for a candidate tool invocation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum PolicyDecision {
    /// Pre-authorized read-only, rule-allowed, or mode-approved action; execute without prompting.
    Allow,
    /// Requires owner approval; pause at 0 extra LLM turns when unattended.
    DeferForApproval { summary: String },
    /// Hard-denied (such as explicit `deny` rules, `Plan`/`DontAsk`, or background-wake schedule mutations); never escalates to Outbox.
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

/// Orthogonal unattended permission evaluator combining:
/// 1. Background-wake anti-self-escalation clamps,
/// 2. Declarative `deny` > `ask` > `allow` [`PermissionRuleSet`] rules,
/// 3. Permanent built-in high-risk `ask` guardrails,
/// 4. Orthogonal [`OwnerPermissionMode`] defaults + optional pluggable [`RiskClassifier`].
#[derive(Clone, Default)]
pub struct UnattendedPolicy {
    config: PermissionConfig,
    extra_readonly_tools: BTreeSet<String>,
    risk_classifier: Option<Arc<dyn RiskClassifier>>,
    daemon_home: Option<DaemonHomeMemory>,
    cwd: Option<PathBuf>,
}

impl fmt::Debug for UnattendedPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UnattendedPolicy")
            .field("config", &self.config)
            .field("extra_readonly_tools", &self.extra_readonly_tools)
            .field("has_risk_classifier", &self.risk_classifier.is_some())
            .field("daemon_home", &self.daemon_home)
            .field("cwd", &self.cwd)
            .finish()
    }
}

impl UnattendedPolicy {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_permission_mode(mut self, mode: OwnerPermissionMode) -> Self {
        self.config.mode = mode;
        self
    }

    pub fn permission_mode(&self) -> OwnerPermissionMode {
        self.config.mode
    }

    pub fn with_rules(mut self, rules: PermissionRuleSet) -> Self {
        self.config.rules = rules;
        self
    }

    pub fn rules(&self) -> &PermissionRuleSet {
        &self.config.rules
    }

    pub fn with_permission_config(mut self, config: PermissionConfig) -> Self {
        self.config = config;
        self
    }

    pub fn permission_config(&self) -> &PermissionConfig {
        &self.config
    }

    /// Attaches an optional pluggable [`RiskClassifier`] (for example, a future LLM safety
    /// classifier) consulted during direct Owner [`OwnerPermissionMode::Auto`] evaluation.
    pub fn with_risk_classifier(mut self, classifier: Arc<dyn RiskClassifier>) -> Self {
        self.risk_classifier = Some(classifier);
        self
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

    /// Attaches [`DaemonHomeMemory`] so `instructions.md` constitutional protections and
    /// `PersonalNotes` (`index.md`, `notes/**`) write exemptions are enforced at policy evaluation time.
    pub fn with_daemon_home(mut self, home: DaemonHomeMemory) -> Self {
        self.daemon_home = Some(home);
        self
    }

    pub fn daemon_home(&self) -> Option<&DaemonHomeMemory> {
        self.daemon_home.as_ref()
    }

    /// Sets the live working directory used to resolve relative paths against [`Self::daemon_home`].
    pub fn with_cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }

    pub fn evaluate(
        &self,
        profile: &AccessProfile,
        tool_name: &str,
        canonical_args: &Value,
    ) -> PolicyDecision {
        let tool = tool_name.trim();
        match profile {
            AccessProfile::Owner {
                in_isolated_worktree,
                allowlisted_build_commands,
                is_background_wake,
            } => {
                // Step 1: Background wakes never self-escalate standing schedules, and clamp Bypass -> Auto.
                if *is_background_wake && tool == "schedule" {
                    match canonical_args.get("action").and_then(Value::as_str) {
                        Some("follow_up" | "list" | "history") => {}
                        Some(action) => {
                            return PolicyDecision::Deny {
                                reason: format!(
                                    "Schedule action `{action}` is denied during background wakes (only `follow_up`, `list`, and `history` are permitted without direct human prompt)."
                                ),
                            };
                        }
                        None => {
                            return PolicyDecision::Deny {
                                reason: "Schedule invocation without a read-only or `follow_up` action is denied during background wakes.".to_owned(),
                            };
                        }
                    }
                }

                let effective_mode =
                    if *is_background_wake && self.config.mode == OwnerPermissionMode::Bypass {
                        OwnerPermissionMode::Auto
                    } else {
                        self.config.mode
                    };

                // Step 2: Top-tier constitutional guard protecting `<daemon_dir>/home/instructions.md`
                // above user `allow` rules and (on background wakes) above `Bypass`.
                if let Some(ref home) = self.daemon_home {
                    let base_cwd = self.cwd.as_deref().unwrap_or_else(|| home.home_dir());
                    if tool_mutates_daemon_instructions(home, base_cwd, tool, canonical_args) {
                        if *is_background_wake {
                            return PolicyDecision::Deny {
                                reason: format!(
                                    "Modifying protected daemon instructions `{}` is denied during background wakes.",
                                    home.instructions_path().display()
                                ),
                            };
                        }
                        if let Some(rule) = self.config.rules.match_deny(tool, canonical_args) {
                            return PolicyDecision::Deny {
                                reason: format!(
                                    "Tool `{tool}` is denied by `permissions.deny` rule `{rule}`."
                                ),
                            };
                        }
                        if effective_mode != OwnerPermissionMode::Bypass
                            && let Some(rule) = self.config.rules.match_ask(tool, canonical_args)
                        {
                            return finalize_ask(
                                effective_mode,
                                format!(
                                    "Tool `{tool}` matched `permissions.ask` rule `{rule}` and requires owner approval."
                                ),
                            );
                        }
                        if effective_mode == OwnerPermissionMode::Bypass {
                            return PolicyDecision::Allow;
                        }
                        return finalize_ask(
                            effective_mode,
                            format!(
                                "Modifying protected daemon instructions `{}` requires explicit owner approval.",
                                home.instructions_path().display()
                            ),
                        );
                    }
                }

                // Step 3: Explicit user `deny` rules override EVERYTHING (including Bypass and allow).
                if let Some(rule) = self.config.rules.match_deny(tool, canonical_args) {
                    return PolicyDecision::Deny {
                        reason: format!(
                            "Tool `{tool}` is denied by `permissions.deny` rule `{rule}`."
                        ),
                    };
                }

                // Step 4: Explicit user `ask` rules override `allow` and mode defaults
                // (skipped only in Bypass on direct Owner turns; becomes Deny in Plan/DontAsk).
                if effective_mode != OwnerPermissionMode::Bypass
                    && let Some(rule) = self.config.rules.match_ask(tool, canonical_args)
                {
                    return finalize_ask(
                        effective_mode,
                        format!(
                            "Tool `{tool}` matched `permissions.ask` rule `{rule}` and requires owner approval."
                        ),
                    );
                }

                // Step 4b: Personal-note exemption (`index.md`, `notes/**`) after user deny/ask
                // rules and respecting `OwnerPermissionMode::Plan` read-only enforcement.
                if let Some(ref home) = self.daemon_home {
                    let base_cwd = self.cwd.as_deref().unwrap_or_else(|| home.home_dir());
                    if is_personal_notes_file_call(home, base_cwd, tool, canonical_args) {
                        if effective_mode == OwnerPermissionMode::Plan
                            && is_mutating_file_tool(tool)
                        {
                            return PolicyDecision::Deny {
                                reason: format!(
                                    "Tool `{tool}` is denied in `plan` mode (read-only inspection only)."
                                ),
                            };
                        }
                        return PolicyDecision::Allow;
                    }
                }

                // Step 5: Explicit user `allow` rules (Plan mode remains strictly read-only).
                if self
                    .config
                    .rules
                    .match_allow(tool, canonical_args)
                    .is_some()
                {
                    if effective_mode == OwnerPermissionMode::Plan
                        && !self.is_plan_readonly_call(tool, canonical_args)
                    {
                        return PolicyDecision::Deny {
                            reason: format!(
                                "Tool `{tool}` is denied in `plan` mode (read-only inspection only)."
                            ),
                        };
                    }
                    return PolicyDecision::Allow;
                }

                // Step 6: Built-in high-risk guardrails (active in Auto, AcceptEdits, Default,
                // Plan, DontAsk; skipped only in direct-Owner Bypass).
                if effective_mode != OwnerPermissionMode::Bypass
                    && let Some(risk_reason) = detect_builtin_high_risk(tool, canonical_args)
                {
                    return finalize_ask(effective_mode, risk_reason);
                }

                // Step 7: Orthogonal mode fallback (+ optional RiskClassifier in Auto).
                if effective_mode == OwnerPermissionMode::Bypass {
                    return PolicyDecision::Allow;
                }

                if effective_mode == OwnerPermissionMode::Plan {
                    if self.is_plan_readonly_call(tool, canonical_args) {
                        return PolicyDecision::Allow;
                    }
                    return PolicyDecision::Deny {
                        reason: format!(
                            "Tool `{tool}` is denied in `plan` mode (read-only inspection only)."
                        ),
                    };
                }

                // Always-allowed read-only builtins, read-only first-party tools, and host-verified
                // read-only MCP tools (`readOnlyHint: true`).
                if is_owner_always_allowed_builtin(tool)
                    || is_owner_readonly_first_party_builtin(tool)
                    || self.extra_readonly_tools.contains(tool)
                {
                    return PolicyDecision::Allow;
                }

                let direct_owner_auto =
                    effective_mode == OwnerPermissionMode::Auto && !*is_background_wake;

                match tool {
                    "schedule" => match canonical_args.get("action").and_then(Value::as_str) {
                        Some("follow_up" | "list" | "history") => PolicyDecision::Allow,
                        Some("create" | "pause" | "resume" | "remove" | "run_now") => {
                            PolicyDecision::Allow
                        }
                        Some(action) => finalize_ask(
                            effective_mode,
                            format!(
                                "Schedule action `{action}` modifies standing schedules and requires owner approval."
                            ),
                        ),
                        None => finalize_ask(
                            effective_mode,
                            "Schedule invocation without a read-only or `follow_up` action requires owner approval."
                                .to_owned(),
                        ),
                    },
                    "write" | "edit" | "hashline_edit" | "apply_patch" => {
                        if effective_mode == OwnerPermissionMode::AcceptEdits || *in_isolated_worktree
                        {
                            return PolicyDecision::Allow;
                        }
                        if direct_owner_auto {
                            if let Some(decision) =
                                self.consult_risk_classifier(profile, tool, canonical_args)
                            {
                                return decision;
                            }
                            return PolicyDecision::Allow;
                        }
                        let target_hint = canonical_args
                            .get("path")
                            .and_then(Value::as_str)
                            .map(|path| format!(" on `{}`", summarize_snippet(path, 80)))
                            .unwrap_or_default();
                        finalize_ask(
                            effective_mode,
                            format!(
                                "File modification via `{tool}`{target_hint} outside an isolated worktree requires `workspace_enter` or owner approval."
                            ),
                        )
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
                            } else if direct_owner_auto {
                                if let Some(decision) =
                                    self.consult_risk_classifier(profile, tool, canonical_args)
                                {
                                    return decision;
                                }
                                PolicyDecision::Allow
                            } else {
                                finalize_ask(
                                    effective_mode,
                                    format!(
                                        "Shell command `{}` requires owner approval.",
                                        summarize_snippet(cmd, 120)
                                    ),
                                )
                            }
                        }
                        None => finalize_ask(
                            effective_mode,
                            "Shell invocation without a string `command` argument requires owner approval."
                                .to_owned(),
                        ),
                    },
                    "spawn_agent" => {
                        if direct_owner_auto {
                            if let Some(decision) =
                                self.consult_risk_classifier(profile, tool, canonical_args)
                            {
                                return decision;
                            }
                            return PolicyDecision::Allow;
                        }
                        finalize_ask(
                            effective_mode,
                            "Spawning a subagent via `spawn_agent` requires owner approval."
                                .to_owned(),
                        )
                    }
                    _ => {
                        // External/mutating MCP tools, `codemode`, and unknown tools require
                        // explicit `allow` rules, `Bypass`, or approval (unless an attached
                        // `RiskClassifier` explicitly approves them in `Auto`).
                        if direct_owner_auto
                            && let Some(decision) =
                                self.consult_risk_classifier(profile, tool, canonical_args)
                        {
                            return decision;
                        }
                        finalize_ask(
                            effective_mode,
                            format!(
                                "Tool `{tool}` is not pre-authorized for unattended execution and requires owner approval."
                            ),
                        )
                    }
                }
            }
        }
    }

    fn is_plan_readonly_call(&self, tool: &str, canonical_args: &Value) -> bool {
        if is_core_readonly_builtin(tool)
            || matches!(
                tool,
                "session_search"
                    | "memory_search"
                    | "skill_view"
                    | "skills_list"
                    | "wait_agent"
                    | "list_agents"
            )
            || self.extra_readonly_tools.contains(tool)
        {
            return true;
        }
        if tool == "schedule" {
            return matches!(
                canonical_args.get("action").and_then(Value::as_str),
                Some("list" | "history")
            );
        }
        if tool == "bash" {
            return canonical_args
                .get("command")
                .and_then(Value::as_str)
                .is_some_and(is_safe_readonly_shell_command);
        }
        false
    }

    fn consult_risk_classifier(
        &self,
        profile: &AccessProfile,
        tool_name: &str,
        canonical_args: &Value,
    ) -> Option<PolicyDecision> {
        self.risk_classifier
            .as_ref()
            .and_then(|classifier| classifier.classify(profile, tool_name, canonical_args))
    }
}

fn finalize_ask(mode: OwnerPermissionMode, summary: String) -> PolicyDecision {
    match mode {
        OwnerPermissionMode::Plan | OwnerPermissionMode::DontAsk => {
            PolicyDecision::Deny { reason: summary }
        }
        OwnerPermissionMode::Default
        | OwnerPermissionMode::AcceptEdits
        | OwnerPermissionMode::Auto => PolicyDecision::DeferForApproval { summary },
        OwnerPermissionMode::Bypass => PolicyDecision::Allow,
    }
}

/// Suggests a narrow, safe `permissions.allow` rule for an approval card's "Remember Rule" button.
///
/// Returns `None` for any call matching built-in high-risk guardrails, compound/redirected shell
/// commands, or arbitrary shell/script interpreters (`sh`, `bash`, `python3`, `node`, `eval`, etc.)
/// so dangerous actions remain one-time approval only.
pub fn suggest_allow_rule(tool_name: &str, canonical_args: &Value) -> Option<String> {
    let tool = tool_name.trim();
    if tool.is_empty()
        || detect_builtin_high_risk(tool, canonical_args).is_some()
        || tool_targets_instructions_md_stateless(tool, canonical_args)
    {
        return None;
    }

    match tool {
        "bash" => {
            let cmd = canonical_args.get("command").and_then(Value::as_str)?;
            suggest_safe_bash_allow_rule(cmd)
        }
        "read" => Some("Read".to_owned()),
        "write" => Some("Write".to_owned()),
        "edit" => Some("Edit".to_owned()),
        "hashline_edit" => Some("HashlineEdit".to_owned()),
        "apply_patch" => Some("ApplyPatch".to_owned()),
        "spawn_agent" => {
            let agent = canonical_args
                .get("agent")
                .or_else(|| canonical_args.get("name"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty() && !s.contains(['(', ')', '*', '\n', '\r']));
            match agent {
                Some(agent) => Some(format!("SpawnAgent({agent})")),
                None => Some("SpawnAgent".to_owned()),
            }
        }
        "schedule" => {
            let action = canonical_args
                .get("action")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty() && !s.contains(['(', ')', '*', '\n', '\r']))?;
            Some(format!("Schedule({action})"))
        }
        other => (!other.contains(['(', ')', '\n', '\r'])).then(|| other.to_owned()),
    }
}

/// Detects permanent built-in high-risk actions that always prompt for approval (in `Default`,
/// `AcceptEdits`, and `Auto`) or deny (in `Plan` / `DontAsk`), unless explicitly pre-authorized by
/// `permissions.allow` or skipped in direct-Owner `Bypass`.
pub fn detect_builtin_high_risk(tool_name: &str, canonical_args: &Value) -> Option<String> {
    let tool = canonicalize_rule_tool_name(tool_name);
    match tool.as_str() {
        "read" | "write" | "edit" | "hashline_edit" | "apply_patch" => {
            for path in extract_file_paths(tool.as_str(), canonical_args) {
                if is_sensitive_credential_path(&path) {
                    return Some(format!(
                        "Accessing sensitive path `{}` via `{tool}` requires owner approval.",
                        summarize_snippet(&path, 80)
                    ));
                }
            }
            None
        }
        "bash" => {
            let cmd = canonical_args.get("command").and_then(Value::as_str)?;
            detect_high_risk_bash_command(cmd)
        }
        _ => None,
    }
}

fn detect_high_risk_bash_command(cmd: &str) -> Option<String> {
    // 1. Check pipelines for remote download piped into a shell/interpreter (`curl ... | sh`).
    if has_pipe_to_shell_remote_exec(cmd) {
        return Some(format!(
            "High-risk remote pipe-to-shell command `{}` requires owner approval.",
            summarize_snippet(cmd, 120)
        ));
    }

    // 2. Inspect every compound segment (`&&`, `||`, `;`, `|`, `\n`, `$(...)`, backticks).
    for segment in extract_shell_segments(cmd) {
        if let Some(reason) = detect_high_risk_bash_segment(&segment) {
            return Some(reason);
        }
    }
    None
}

fn has_pipe_to_shell_remote_exec(cmd: &str) -> bool {
    for chain in split_shell_outside_quotes(cmd, &[";", "&&", "||", "\n"]) {
        let pipe_parts = split_shell_outside_quotes(&chain, &["|"]);
        if pipe_parts.len() < 2 {
            continue;
        }
        let mut saw_downloader = false;
        for part in pipe_parts {
            let words = loose_shell_words(&part);
            let Some((prog, _)) = unwrap_command_program(&words) else {
                continue;
            };
            if matches!(prog, "curl" | "wget" | "fetch") {
                saw_downloader = true;
            } else if saw_downloader
                && matches!(
                    prog,
                    "sh" | "bash"
                        | "zsh"
                        | "dash"
                        | "ksh"
                        | "ash"
                        | "python"
                        | "python3"
                        | "node"
                        | "perl"
                        | "ruby"
                        | "eval"
                )
            {
                return true;
            }
        }
    }
    false
}

fn detect_high_risk_bash_segment(segment: &str) -> Option<String> {
    let words = loose_shell_words(segment);
    let (program, args) = unwrap_command_program(&words)?;

    // Check if any token references a sensitive credential/config file.
    for arg in args {
        let candidate = arg
            .split_once('=')
            .map(|(_, rhs)| rhs)
            .unwrap_or(arg.as_str());
        if is_sensitive_credential_path(candidate) {
            return Some(format!(
                "Shell command touching sensitive path `{}` requires owner approval.",
                summarize_snippet(candidate, 80)
            ));
        }
    }

    // Privilege escalation & system control.
    if matches!(
        program,
        "sudo"
            | "su"
            | "doas"
            | "launchctl"
            | "systemctl"
            | "shutdown"
            | "reboot"
            | "halt"
            | "poweroff"
            | "mkfs"
            | "wipefs"
            | "shred"
            | "killall"
    ) || program.starts_with("mkfs.")
    {
        return Some(format!(
            "High-risk system/privilege command `{}` requires owner approval.",
            summarize_snippet(segment, 120)
        ));
    }

    match program {
        "rm" => {
            let mut recursive = false;
            let mut force = false;
            let mut targets = Vec::new();
            let mut end_of_flags = false;
            for arg in args {
                if !end_of_flags && arg == "--" {
                    end_of_flags = true;
                    continue;
                }
                if !end_of_flags && arg.starts_with("--") {
                    if arg == "--recursive" {
                        recursive = true;
                    } else if arg == "--force" {
                        force = true;
                    }
                } else if !end_of_flags && arg.starts_with('-') && arg.len() > 1 {
                    for ch in arg[1..].chars() {
                        if matches!(ch, 'r' | 'R') {
                            recursive = true;
                        } else if ch == 'f' {
                            force = true;
                        }
                    }
                } else {
                    targets.push(arg.as_str());
                }
            }
            let targets_root_or_home = targets.iter().any(|t| {
                matches!(
                    t.trim(),
                    "/" | "/*" | "~" | "~/" | "~/*" | "$HOME" | "${HOME}" | "$HOME/*"
                )
            });
            if (recursive && force) || (recursive && targets_root_or_home) || targets_root_or_home {
                return Some(format!(
                    "High-risk destructive deletion `{}` requires owner approval.",
                    summarize_snippet(segment, 120)
                ));
            }
        }
        "dd" => {
            if args
                .iter()
                .any(|arg| arg.starts_with("if=") || arg.starts_with("of="))
            {
                return Some(format!(
                    "High-risk raw disk operation `{}` requires owner approval.",
                    summarize_snippet(segment, 120)
                ));
            }
        }
        "diskutil" => {
            if args.first().is_some_and(|sub| {
                let lower = sub.to_ascii_lowercase();
                lower.starts_with("erase")
                    || lower.starts_with("partition")
                    || lower.starts_with("zero")
            }) {
                return Some(format!(
                    "High-risk disk operation `{}` requires owner approval.",
                    summarize_snippet(segment, 120)
                ));
            }
        }
        "chmod" => {
            let recursive = args.iter().any(|a| {
                a == "-R"
                    || a == "--recursive"
                    || (a.starts_with('-') && !a.starts_with("--") && a.contains('R'))
            });
            let world_writable = args
                .iter()
                .any(|a| a == "777" || a == "0777" || a == "a+rwx");
            let root_target = args.iter().any(|a| a == "/");
            if (recursive && world_writable) || root_target {
                return Some(format!(
                    "High-risk permission mutation `{}` requires owner approval.",
                    summarize_snippet(segment, 120)
                ));
            }
        }
        "pkill" => {
            if args
                .iter()
                .any(|a| a == "-9" || a == "-KILL" || a == "-SIGKILL")
            {
                return Some(format!(
                    "High-risk process termination `{}` requires owner approval.",
                    summarize_snippet(segment, 120)
                ));
            }
        }
        "kill" => {
            let sigkill = args
                .iter()
                .any(|a| a == "-9" || a == "-KILL" || a == "-SIGKILL");
            let broad_target = args.iter().any(|a| a == "-1" || a == "1");
            if sigkill && broad_target {
                return Some(format!(
                    "High-risk process termination `{}` requires owner approval.",
                    summarize_snippet(segment, 120)
                ));
            }
        }
        "git" => {
            if let Some((sub, rest)) = extract_git_subcommand(args) {
                let high_risk = match sub {
                    "push" => true,
                    "reset" => rest.iter().any(|a| a == "--hard"),
                    "clean" => rest.iter().any(|a| {
                        a == "--force"
                            || (a.starts_with('-') && !a.starts_with("--") && a.contains('f'))
                    }),
                    "checkout" => rest
                        .windows(2)
                        .any(|w| w[0] == "--" && (w[1] == "." || w[1] == "./")),
                    "restore" => rest.iter().any(|a| a == "." || a == "./"),
                    _ => false,
                };
                if high_risk {
                    return Some(format!(
                        "High-risk Git command `{}` requires owner approval.",
                        summarize_snippet(segment, 120)
                    ));
                }
            }
        }
        "npm" | "pnpm" | "yarn" | "cargo" | "poetry" => {
            if args.first().map(String::as_str) == Some("publish") {
                return Some(format!(
                    "High-risk package publish `{}` requires owner approval.",
                    summarize_snippet(segment, 120)
                ));
            }
        }
        "twine" => {
            if args.first().map(String::as_str) == Some("upload") {
                return Some(format!(
                    "High-risk package upload `{}` requires owner approval.",
                    summarize_snippet(segment, 120)
                ));
            }
        }
        "gh" => {
            let sub1 = args.first().map(String::as_str);
            let sub2 = args.get(1).map(String::as_str);
            if matches!(
                (sub1, sub2),
                (Some("pr"), Some("merge"))
                    | (Some("release"), Some("create" | "delete"))
                    | (Some("repo"), Some("delete"))
            ) {
                return Some(format!(
                    "High-risk GitHub mutation `{}` requires owner approval.",
                    summarize_snippet(segment, 120)
                ));
            }
        }
        "kubectl" => {
            if args
                .first()
                .is_some_and(|s| matches!(s.as_str(), "delete" | "apply" | "drain" | "cordon"))
            {
                return Some(format!(
                    "High-risk cluster mutation `{}` requires owner approval.",
                    summarize_snippet(segment, 120)
                ));
            }
        }
        "terraform" | "tofu" => {
            if args
                .first()
                .is_some_and(|s| matches!(s.as_str(), "destroy" | "apply"))
            {
                return Some(format!(
                    "High-risk infrastructure mutation `{}` requires owner approval.",
                    summarize_snippet(segment, 120)
                ));
            }
        }
        "helm" => {
            if args
                .first()
                .is_some_and(|s| matches!(s.as_str(), "uninstall" | "delete"))
            {
                return Some(format!(
                    "High-risk Helm mutation `{}` requires owner approval.",
                    summarize_snippet(segment, 120)
                ));
            }
        }
        "eval"
            if segment.contains("curl")
                || segment.contains("wget")
                || segment.contains("$(")
                || segment.contains('`') =>
        {
            return Some(format!(
                "High-risk dynamic `eval` command `{}` requires owner approval.",
                summarize_snippet(segment, 120)
            ));
        }
        _ => {}
    }

    None
}

fn is_sensitive_credential_path(raw: &str) -> bool {
    let trimmed = raw.trim().trim_matches(['\'', '"']);
    if trimmed.is_empty() {
        return false;
    }
    let norm = normalize_path_for_match(trimmed);
    let lower = norm.to_ascii_lowercase();
    let base = basename_of(&lower);

    // Explicitly allow safe template/example env files.
    if matches!(
        base,
        ".env.example" | ".env.sample" | ".env.template" | ".env.dist"
    ) {
        return false;
    }
    if base == ".env" || base.starts_with(".env.") {
        return true;
    }

    if matches!(base, "id_rsa" | "id_ed25519" | "id_ecdsa" | "id_dsa") {
        return true;
    }

    for dir in ["/.ssh/", "/.aws/", "/.gnupg/"] {
        if lower.contains(dir)
            || lower.starts_with(&dir[1..])
            || lower.starts_with(&format!("~{dir}"))
            || lower == dir.trim_matches('/')
            || lower == format!("~/{}", dir.trim_matches('/'))
        {
            return true;
        }
    }

    for pi_secret in [
        "/.pi/agent/auth.json",
        "/.pi/agent/channels.json",
        "/.pi/agent/daemon/state.db",
    ] {
        let without_slash = &pi_secret[1..];
        if lower.ends_with(pi_secret) || lower == without_slash || lower == format!("~{pi_secret}")
        {
            return true;
        }
    }

    false
}

fn is_core_readonly_builtin(tool: &str) -> bool {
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
    is_core_readonly_builtin(tool)
        || matches!(
            tool,
            "workspace_enter" | "checkpoint_save" | "session_search" | "memory_search" | "memory"
        )
}

fn is_owner_readonly_first_party_builtin(tool: &str) -> bool {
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
