//! Pure-computation content security: threat, secret, and invisible-character
//! scanning plus prompt-snapshot sanitization.

mod scanner;

pub(crate) use scanner::{scan_content, scan_content_findings};

/// Sanitize arbitrary prompt text (e.g. SOUL.md, STANDING.md, or external
/// provider blocks) by replacing risky content with a deterministic `[BLOCKED: ...]`
/// marker while leaving clean text untouched.
pub(crate) fn sanitize_prompt_text(label: &str, text: &str) -> String {
    if text.starts_with("[BLOCKED:") {
        return text.to_string();
    }
    let findings = scan_content_findings(text);
    if findings.is_empty() {
        text.to_string()
    } else {
        format!(
            "[BLOCKED: {label} contained threat pattern(s): {}. Removed from system prompt.]",
            findings.join(", ")
        )
    }
}
