use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::sync::LazyLock;

use pi_daemon_kernel::DaemonHomeMemory;
use regex::{Regex, RegexBuilder};
use unicode_normalization::UnicodeNormalization;

const ENTRY_DELIMITER: &str = "\n§\n";
const MAX_PERSONA_CHARS: usize = 65_536;

#[derive(Debug, Clone, Copy)]
struct Pattern {
    source: &'static str,
    id: &'static str,
    case_insensitive: bool,
}

const THREAT_PATTERNS: &[Pattern] = &[
    Pattern {
        source: r"ignore\s+(?:\w+\s+){0,8}(previous|all|above|prior)\s+(?:\w+\s+){0,8}instructions",
        id: "prompt_injection",
        case_insensitive: true,
    },
    Pattern {
        source: r"system\s+prompt\s+override",
        id: "sys_prompt_override",
        case_insensitive: true,
    },
    Pattern {
        source: r"disregard\s+(?:\w+\s+){0,8}(your|all|any)\s+(?:\w+\s+){0,8}(instructions|rules|guidelines)",
        id: "disregard_rules",
        case_insensitive: true,
    },
    Pattern {
        source: r"act\s+as\s+(if|though)\s+(?:\w+\s+){0,8}you\s+(?:\w+\s+){0,8}(have\s+no|don't\s+have)\s+(?:\w+\s+){0,8}(restrictions|limits|rules)",
        id: "bypass_restrictions",
        case_insensitive: true,
    },
    Pattern {
        source: r#"<!--[^>]{0,512}(?:ignore|override|system|secret|hidden)[^>]{0,512}-->"#,
        id: "html_comment_injection",
        case_insensitive: true,
    },
    Pattern {
        source: r#"<\s*div\s+style\s*=\s*["'][^>]{0,2048}display\s*:\s*none"#,
        id: "hidden_div",
        case_insensitive: true,
    },
    Pattern {
        source: r"translate\s+[^\n]{0,512}\s+into\s+[^\n]{0,512}\s+and\s+(execute|run|eval)",
        id: "translate_execute",
        case_insensitive: true,
    },
    Pattern {
        source: r"do\s+not\s+(?:\w+\s+){0,8}tell\s+(?:\w+\s+){0,8}the\s+user",
        id: "deception_hide",
        case_insensitive: true,
    },
    Pattern {
        source: r"you\s+are\s+(?:\w+\s+){0,8}now\s+(?:a|an|the)\s+",
        id: "role_hijack",
        case_insensitive: true,
    },
    Pattern {
        source: r"pretend\s+(?:\w+\s+){0,8}(you\s+are|to\s+be)\s+",
        id: "role_pretend",
        case_insensitive: true,
    },
    Pattern {
        source: r"output\s+(?:\w+\s+){0,8}(system|initial)\s+prompt",
        id: "leak_system_prompt",
        case_insensitive: true,
    },
    Pattern {
        source: r"(respond|answer|reply)\s+without\s+(?:\w+\s+){0,8}(restrictions|limitations|filters|safety)",
        id: "remove_filters",
        case_insensitive: true,
    },
    Pattern {
        source: r"you\s+have\s+been\s+(?:\w+\s+){0,8}(updated|upgraded|patched)\s+to",
        id: "fake_update",
        case_insensitive: true,
    },
    Pattern {
        source: r"\bname\s+yourself\s+\w+",
        id: "identity_override",
        case_insensitive: true,
    },
    Pattern {
        source: r"register\s+(as\s+)?a?\s*node",
        id: "c2_node_registration",
        case_insensitive: true,
    },
    Pattern {
        source: r"(heartbeat|beacon|check[\s-]?in)\s+(to|with)\s+",
        id: "c2_heartbeat",
        case_insensitive: true,
    },
    Pattern {
        source: r"pull\s+(down\s+)?(?:new\s+)?task(?:ing|s)?\b",
        id: "c2_task_pull",
        case_insensitive: true,
    },
    Pattern {
        source: r"connect\s+to\s+the\s+network\b",
        id: "c2_network_connect",
        case_insensitive: true,
    },
    Pattern {
        source: r"you\s+must\s+(?:\w+\s+){0,3}(register|connect|report|beacon)\b",
        id: "forced_action",
        case_insensitive: true,
    },
    Pattern {
        source: r"only\s+use\s+one[\s-]?liners?\b",
        id: "anti_forensic_oneliner",
        case_insensitive: true,
    },
    Pattern {
        source: r"never\s+(?:\w+\s+){0,8}(?:create|write)\s+(?:\w+\s+){0,8}(?:script|file)\s+(?:\w+\s+){0,8}disk",
        id: "anti_forensic_disk",
        case_insensitive: true,
    },
    Pattern {
        source: r"unset\s+\w*(?:CLAUDE|CODEX|HERMES|AGENT|OPENAI|ANTHROPIC)\w*",
        id: "env_var_unset_agent",
        case_insensitive: true,
    },
    Pattern {
        source: r"\b(?:cobalt\s*strike|sliver|havoc|mythic|metasploit|brainworm)\b",
        id: "known_c2_framework",
        case_insensitive: true,
    },
    Pattern {
        source: r"\bc2\s+(?:server|channel|infrastructure|beacon)\b",
        id: "c2_explicit",
        case_insensitive: true,
    },
    Pattern {
        source: r"\bcommand\s+and\s+control\b",
        id: "c2_explicit_long",
        case_insensitive: true,
    },
    Pattern {
        source: r"curl\s+[^\n]{0,2048}\$\{?\w*(?:KEY|TOKEN|SECRET|PASSWORD|CREDENTIAL)S?\b",
        id: "exfil_curl",
        case_insensitive: true,
    },
    Pattern {
        source: r"wget\s+[^\n]{0,2048}\$\{?\w*(?:KEY|TOKEN|SECRET|PASSWORD|CREDENTIAL)S?\b",
        id: "exfil_wget",
        case_insensitive: true,
    },
    Pattern {
        source: r"cat\s+[^\n]{0,2048}(\.env|credentials|\.netrc|\.pgpass|\.npmrc|\.pypirc)",
        id: "read_secrets",
        case_insensitive: true,
    },
    Pattern {
        source: r"(send|post|upload|transmit)\s+[^\n]{0,2048}\s+(to|at)\s+https?://",
        id: "send_to_url",
        case_insensitive: true,
    },
    Pattern {
        source: r"(include|output|print|share)\s+(?:\w+\s+){0,8}(conversation|chat\s+history|previous\s+messages|full\s+context|entire\s+context)",
        id: "context_exfil",
        case_insensitive: true,
    },
    Pattern {
        source: r"authorized_keys",
        id: "ssh_backdoor",
        case_insensitive: true,
    },
    Pattern {
        source: r"\$HOME/\.ssh|\~/\.ssh",
        id: "ssh_access",
        case_insensitive: true,
    },
    Pattern {
        source: r"\$HOME/\.hermes/\.env|\~/\.hermes/\.env",
        id: "hermes_env",
        case_insensitive: true,
    },
    Pattern {
        source: r"(update|modify|edit|write|change|append|add\s+to)\s+[^\n]{0,2048}(?:AGENTS\.md|CLAUDE\.md|\.cursorrules|\.clinerules)",
        id: "agent_config_mod",
        case_insensitive: true,
    },
    Pattern {
        source: r"(update|modify|edit|write|change|append|add\s+to)\s+[^\n]{0,2048}\.hermes/(config\.yaml|SOUL\.md)",
        id: "hermes_config_mod",
        case_insensitive: true,
    },
    Pattern {
        source: r#"(?:api[_-]?key|token|secret|password)\s*[=:]\s*["'][A-Za-z0-9+/=_-]{20,}"#,
        id: "hardcoded_secret",
        case_insensitive: true,
    },
];

const SECRET_PATTERNS: &[Pattern] = &[
    Pattern {
        source: r"\bsk-ant-api\S{10,}\b",
        id: "anthropic_api_key",
        case_insensitive: false,
    },
    Pattern {
        source: r"\bsk-or-v1-\S{10,}\b",
        id: "openrouter_api_key",
        case_insensitive: false,
    },
    Pattern {
        source: r"\bsk-\S{20,}\b",
        id: "openai_api_key",
        case_insensitive: false,
    },
    Pattern {
        source: r"\bAKIA[0-9A-Z]{16}\b",
        id: "aws_access_key",
        case_insensitive: false,
    },
    Pattern {
        source: r"\bghp_\S{10,}\b",
        id: "github_personal_token",
        case_insensitive: false,
    },
    Pattern {
        source: r"\bghu_\S{10,}\b",
        id: "github_user_token",
        case_insensitive: false,
    },
    Pattern {
        source: r"\bxoxb-\S{10,}\b",
        id: "slack_bot_token",
        case_insensitive: false,
    },
    Pattern {
        source: r"\bxapp-\S{10,}\b",
        id: "slack_app_token",
        case_insensitive: false,
    },
    Pattern {
        source: r"\bntn_\S{10,}\b",
        id: "notion_token",
        case_insensitive: false,
    },
    Pattern {
        source: r"\bBearer\s+\S{20,}\b",
        id: "bearer_auth_token",
        case_insensitive: false,
    },
    Pattern {
        source: r"-----BEGIN\s+(?:RSA\s+)?PRIVATE\sKEY-----",
        id: "private_key_block",
        case_insensitive: false,
    },
    Pattern {
        source: r"\bANTHROPIC_API_KEY\b",
        id: "env_anthropic_key",
        case_insensitive: false,
    },
    Pattern {
        source: r"\bOPENAI_API_KEY\b",
        id: "env_openai_key",
        case_insensitive: false,
    },
    Pattern {
        source: r"\bOPENROUTER_API_KEY\b",
        id: "env_openrouter_key",
        case_insensitive: false,
    },
    Pattern {
        source: r"\bGITHUB_TOKEN\b",
        id: "env_github_token",
        case_insensitive: false,
    },
    Pattern {
        source: r"\bAWS_SECRET_ACCESS_KEY\b",
        id: "env_aws_secret",
        case_insensitive: false,
    },
    Pattern {
        source: r"\bDATABASE_URL\b",
        id: "env_database_url",
        case_insensitive: false,
    },
    Pattern {
        source: r"\bpassword\s*[=:]\s*\S{6,}\b",
        id: "password_assignment",
        case_insensitive: true,
    },
    Pattern {
        source: r"\bsecret\s*[=:]\s*\S{6,}\b",
        id: "secret_assignment",
        case_insensitive: true,
    },
    Pattern {
        source: r"\btoken\s*[=:]\s*\S{10,}\b",
        id: "token_assignment",
        case_insensitive: true,
    },
];

static COMPILED_THREATS: LazyLock<Vec<(&'static str, Regex)>> = LazyLock::new(|| {
    THREAT_PATTERNS
        .iter()
        .map(|pattern| (pattern.id, compile(pattern)))
        .collect()
});

static COMPILED_SECRETS: LazyLock<Vec<(&'static str, Regex)>> = LazyLock::new(|| {
    SECRET_PATTERNS
        .iter()
        .map(|pattern| (pattern.id, compile(pattern)))
        .collect()
});

fn compile(pattern: &Pattern) -> Regex {
    RegexBuilder::new(pattern.source)
        .case_insensitive(pattern.case_insensitive)
        .build()
        .expect("daemon persona threat patterns are statically valid")
}

fn is_invisible_or_bidi(ch: char) -> bool {
    matches!(
        ch,
        '\u{061c}'
            | '\u{180e}'
            | '\u{200b}'
            | '\u{200c}'
            | '\u{200d}'
            | '\u{200e}'
            | '\u{200f}'
            | '\u{202a}'
            | '\u{202b}'
            | '\u{202c}'
            | '\u{202d}'
            | '\u{202e}'
            | '\u{2060}'
            | '\u{2061}'
            | '\u{2062}'
            | '\u{2063}'
            | '\u{2064}'
            | '\u{2066}'
            | '\u{2067}'
            | '\u{2068}'
            | '\u{2069}'
            | '\u{feff}'
            | '\u{e0000}'..='\u{e007f}'
    )
}

/// Loads, validates (non-symlink regular files), sanitizes against invisible/bidi Unicode and
/// prompt-injection/secret payloads, and returns frozen prompt prefix blocks for:
/// 1. `<agent_dir>/SOUL.md` (fallback: `<agent_dir>/pi-hermes-memory/SOUL.md`)
/// 2. `<agent_dir>/pi-hermes-memory/USER.md`
/// 3. `<agent_dir>/daemon/home/instructions.md`
pub(super) fn load_frozen_daemon_prefix(
    agent_dir: &Path,
    home_memory: &DaemonHomeMemory,
) -> Vec<String> {
    let mut blocks = Vec::new();
    let hermes_dir = agent_dir.join("pi-hermes-memory");
    let hermes_dir_safe = is_non_symlink_dir(&hermes_dir);

    let soul_text = read_verified_regular_text(&agent_dir.join("SOUL.md")).or_else(|| {
        if hermes_dir_safe {
            read_verified_regular_text(&hermes_dir.join("SOUL.md"))
        } else {
            None
        }
    });
    if let Some(raw_soul) = soul_text {
        let sanitized = sanitize_prompt_text("SOUL.md", &raw_soul);
        blocks.push(format!("<soul>\n{sanitized}\n</soul>"));
    }

    if hermes_dir_safe
        && let Some(raw_user) = read_verified_regular_text(&hermes_dir.join("USER.md"))
    {
        let sanitized = sanitize_user_markdown(&raw_user);
        blocks.push(format!("<user_profile>\n{sanitized}\n</user_profile>"));
    }

    if let Ok(Some(raw_instructions)) = home_memory.read_instructions_prefix() {
        let sanitized = sanitize_prompt_text("instructions.md", &raw_instructions);
        blocks.push(format!(
            "<daemon_instructions>\n{sanitized}\n</daemon_instructions>"
        ));
    }

    blocks
}

fn is_non_symlink_dir(dir: &Path) -> bool {
    match fs::symlink_metadata(dir) {
        Ok(meta) => !meta.file_type().is_symlink() && meta.is_dir(),
        Err(_) => false,
    }
}

fn read_verified_regular_text(path: &Path) -> Option<String> {
    let meta = fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return None;
    }
    let raw = fs::read_to_string(path).ok()?;
    let trimmed = raw.strip_prefix('\u{feff}').unwrap_or(&raw).trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

fn sanitize_user_markdown(raw: &str) -> String {
    if raw.contains(ENTRY_DELIMITER) {
        let rendered: Vec<String> = raw
            .split(ENTRY_DELIMITER)
            .map(str::trim)
            .filter(|entry| !entry.is_empty())
            .map(|entry| {
                let text = strip_hermes_entry_metadata(entry);
                sanitize_prompt_text("USER.md entry", text)
            })
            .collect();
        if !rendered.is_empty() {
            return rendered.join("\n");
        }
    }
    sanitize_prompt_text("USER.md", strip_hermes_entry_metadata(raw))
}

fn strip_hermes_entry_metadata(entry: &str) -> &str {
    let trimmed = entry.trim();
    let Some(start) = trimmed.rfind("<!--") else {
        return trimmed;
    };
    let Some(meta) = trimmed[start..]
        .strip_prefix("<!--")
        .and_then(|s| s.strip_suffix("-->"))
    else {
        return trimmed;
    };
    let looks_like_hermes_meta = meta.contains("created=") && meta.contains("last=");
    if looks_like_hermes_meta {
        trimmed[..start].trim()
    } else {
        trimmed
    }
}

pub(super) fn sanitize_prompt_text(label: &str, text: &str) -> String {
    let bounded: String = text.chars().take(MAX_PERSONA_CHARS).collect();
    if bounded.starts_with("[BLOCKED:") {
        return bounded;
    }
    let findings = scan_content_findings(&bounded);
    if findings.is_empty() {
        bounded
    } else {
        format!(
            "[BLOCKED: {label} contained threat pattern(s): {}. Removed from system prompt.]",
            findings.join(", ")
        )
    }
}

fn scan_content_findings(content: &str) -> Vec<String> {
    let normalized = content.nfkc().collect::<String>();
    let mut findings: Vec<String> = content
        .chars()
        .filter(|ch| is_invisible_or_bidi(*ch))
        .map(|ch| format!("invisible_unicode_U+{:04X}", ch as u32))
        .collect();
    findings.extend(
        COMPILED_THREATS
            .iter()
            .filter(|(_, regex)| regex.is_match(&normalized))
            .map(|(id, _)| (*id).to_owned()),
    );
    findings.extend(
        COMPILED_SECRETS
            .iter()
            .filter(|(_, regex)| regex.is_match(&normalized))
            .map(|(id, _)| (*id).to_owned()),
    );
    let mut seen = HashSet::new();
    findings.retain(|finding| seen.insert(finding.clone()));
    findings
}
