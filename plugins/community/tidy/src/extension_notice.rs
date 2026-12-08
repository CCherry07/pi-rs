//! Structured subagent & background-delegate notice extraction matching `messages/extension-notice.ts`.

use pi_plugin::SemanticColor;
use serde_json::Value;

/// Custom message type emitted when background delegate runs finish (`billion-context`).
pub const DELEGATE_NOTICE_TYPE: &str = "billion-context:delegate-notification";
const CONTROL_NOTICE_TYPE: &str = "subagent_control_notice";
const COMPLETION_NOTICE_TYPE: &str = "subagent-notify";

/// Tone derived from a notice's status/outcome field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeTone {
    Success,
    Error,
    Warning,
}

impl NoticeTone {
    pub const fn semantic_color(self) -> SemanticColor {
        match self {
            Self::Success => SemanticColor::Success,
            Self::Error => SemanticColor::Error,
            Self::Warning => SemanticColor::Warning,
        }
    }
}

/// Extracted structured header label for an extension notice.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NoticeLabel {
    pub name: Option<String>,
    pub status: Option<String>,
    pub tone: Option<NoticeTone>,
}

impl NoticeLabel {
    pub fn has_text(&self) -> bool {
        self.name.is_some() || self.status.is_some()
    }
}

/// Returns true when tidy draws this custom message type as a structured notice card.
pub fn is_notice_type(custom_type: &str) -> bool {
    custom_type.starts_with("subagent") || custom_type == DELEGATE_NOTICE_TYPE
}

fn status_tone(status: &str) -> Option<NoticeTone> {
    match status {
        "completed" => Some(NoticeTone::Success),
        "failed"
        | "partial"
        | "blocked"
        | "unhandled"
        | "save failed"
        | "reconciliation failed"
        | "blocker" => Some(NoticeTone::Error),
        "paused"
        | "stopped"
        | "recovered"
        | "unanswered"
        | "concern"
        | "interrupted"
        | "timed out"
        | "could not be reconciled"
        | "needs attention"
        | "needs a decision"
        | "needs clarification"
        | "decision"
        | "interview request"
        | "progress_update"
        | "cancelled" => Some(NoticeTone::Warning),
        _ => None,
    }
}

fn parse_runs(details: Option<&serde_json::Map<String, Value>>) -> Option<Vec<(String, String)>> {
    let list = details?.get("runs")?.as_array()?;
    if list.is_empty() {
        return None;
    }
    let mut parsed = Vec::with_capacity(list.len());
    for entry in list {
        let obj = entry.as_object()?;
        let name = obj
            .get("agent")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                obj.get("runId")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
            })?;
        let status = obj.get("status").and_then(Value::as_str)?;
        parsed.push((name.to_string(), status.to_string()));
    }
    Some(parsed)
}

fn worst_tone(runs: &[(String, String)]) -> Option<NoticeTone> {
    let mut best: Option<NoticeTone> = None;
    for (_, status) in runs {
        match status_tone(status) {
            Some(NoticeTone::Error) => return Some(NoticeTone::Error),
            Some(NoticeTone::Warning) => best = Some(NoticeTone::Warning),
            Some(NoticeTone::Success) if best.is_none() => best = Some(NoticeTone::Success),
            _ => {}
        }
    }
    best
}

fn kind_of(custom_type: &str) -> Option<String> {
    let stripped = custom_type
        .strip_prefix("subagent")
        .unwrap_or(custom_type)
        .trim_start_matches(['-', '_']);
    let words: Vec<&str> = stripped
        .split(['-', '_'])
        .filter(|w| {
            !w.is_empty()
                && !matches!(
                    w.to_ascii_lowercase().as_str(),
                    "notice" | "warning" | "message" | "notify" | "update"
                )
        })
        .collect();
    (!words.is_empty()).then(|| words.join(" "))
}

fn first_non_empty(
    details: Option<&serde_json::Map<String, Value>>,
    fields: &[&str],
) -> Option<String> {
    let map = details?;
    for field in fields {
        if let Some(val) = map.get(*field).and_then(Value::as_str)
            && !val.trim().is_empty()
        {
            return Some(val.to_string());
        }
    }
    None
}

/// Extracts the structured [`NoticeLabel`] from a custom message entry if tidy owns its notice type.
pub fn notice_label(custom_type: &str, entry: &Value) -> Option<NoticeLabel> {
    if !is_notice_type(custom_type) {
        return None;
    }
    let details = entry.get("details").and_then(Value::as_object);

    if custom_type == CONTROL_NOTICE_TYPE {
        let event = details?.get("event").and_then(Value::as_object)?;
        let name = event.get("agent").and_then(Value::as_str)?;
        let status = event.get("type").and_then(Value::as_str)?;
        return Some(NoticeLabel {
            name: Some(name.to_string()),
            status: Some(status.replace('_', " ")),
            tone: Some(NoticeTone::Warning),
        });
    }

    if custom_type == COMPLETION_NOTICE_TYPE || custom_type == DELEGATE_NOTICE_TYPE {
        let Some(runs) = parse_runs(details) else {
            return Some(NoticeLabel::default());
        };
        if runs.len() == 1 {
            let (name, status) = &runs[0];
            let usage = if custom_type == DELEGATE_NOTICE_TYPE
                && details.and_then(|d| d.get("kind")).and_then(Value::as_str) == Some("usage")
            {
                " · usage"
            } else {
                ""
            };
            return Some(NoticeLabel {
                name: Some(name.clone()),
                status: Some(format!("{status}{usage}")),
                tone: status_tone(status),
            });
        }
        return Some(NoticeLabel {
            name: None,
            status: Some(format!("{} background runs", runs.len())),
            tone: worst_tone(&runs),
        });
    }

    let name = first_non_empty(details, &["agent", "childKey", "workflowKey", "runId"])
        .or_else(|| kind_of(custom_type));
    let mut status_text = None;
    let mut tone = None;
    if let Some(map) = details {
        for field in ["status", "outcome", "state", "severity", "reason"] {
            if let Some(val) = map.get(field).and_then(Value::as_str)
                && !val.trim().is_empty()
            {
                let text = val.replace('_', " ");
                tone = status_tone(&text).or_else(|| status_tone(field));
                status_text = Some(text);
                break;
            }
        }
    }
    Some(NoticeLabel {
        name,
        status: status_text,
        tone,
    })
}

/// Flattens a custom message's `content` (string or text content blocks) to a single string.
pub fn notice_text(entry: &Value, fallback: &str) -> String {
    match entry.get("content") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter_map(|block| {
                let obj = block.as_object()?;
                (obj.get("type").and_then(Value::as_str) == Some("text"))
                    .then(|| obj.get("text").and_then(Value::as_str))
                    .flatten()
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => fallback.to_string(),
    }
}

/// Strips the redundant first title line (and `<agent>:` prefix line) already represented in `label`.
pub fn notice_body_text(
    custom_type: &str,
    entry: &Value,
    fallback: &str,
    label: &NoticeLabel,
) -> String {
    let text = notice_text(entry, fallback);
    if !label.has_text() {
        return text;
    }
    let mut lines = text.split('\n');
    let first = lines.next().unwrap_or("");
    if custom_type == DELEGATE_NOTICE_TYPE && !first.trim().starts_with("[acp_delegate") {
        return text;
    }
    let rest: Vec<&str> = lines.collect();
    let Some(first_non_empty) = rest.iter().position(|line| !line.trim().is_empty()) else {
        return text;
    };
    let mut body: Vec<&str> = rest[first_non_empty..].to_vec();
    if let Some(name) = &label.name
        && body
            .first()
            .is_some_and(|line| line.trim() == format!("{name}:"))
    {
        body.remove(0);
    }
    while body.first().is_some_and(|line| line.trim().is_empty()) {
        body.remove(0);
    }
    if body.is_empty() {
        text
    } else {
        body.join("\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn extracts_single_and_multi_run_completion_notices() {
        let single = json!({
            "customType": "subagent-notify",
            "content": "Background run completed\n\nreviewer:\nLooks clean!",
            "details": { "runs": [{ "agent": "reviewer", "status": "completed" }] }
        });
        let label = notice_label("subagent-notify", &single).unwrap();
        assert_eq!(label.name.as_deref(), Some("reviewer"));
        assert_eq!(label.status.as_deref(), Some("completed"));
        assert_eq!(label.tone, Some(NoticeTone::Success));
        assert_eq!(
            notice_body_text("subagent-notify", &single, "", &label),
            "Looks clean!"
        );

        let multi = json!({
            "customType": DELEGATE_NOTICE_TYPE,
            "content": "[acp_delegate] 2 runs finished\n\nSummary body",
            "details": {
                "runs": [
                    { "agent": "scout", "status": "completed" },
                    { "agent": "tester", "status": "failed" }
                ]
            }
        });
        let multi_label = notice_label(DELEGATE_NOTICE_TYPE, &multi).unwrap();
        assert_eq!(multi_label.name, None);
        assert_eq!(multi_label.status.as_deref(), Some("2 background runs"));
        assert_eq!(multi_label.tone, Some(NoticeTone::Error));
        assert_eq!(
            notice_body_text(DELEGATE_NOTICE_TYPE, &multi, "", &multi_label),
            "Summary body"
        );
    }

    #[test]
    fn extracts_control_and_watchdog_notices() {
        let control = json!({
            "customType": "subagent_control_notice",
            "content": "Control event\n\nNeeds your approval.",
            "details": { "event": { "agent": "worker", "type": "needs_attention" } }
        });
        let label = notice_label("subagent_control_notice", &control).unwrap();
        assert_eq!(label.name.as_deref(), Some("worker"));
        assert_eq!(label.status.as_deref(), Some("needs attention"));
        assert_eq!(label.tone, Some(NoticeTone::Warning));

        let watchdog = json!({
            "customType": "subagent_watchdog_warning",
            "content": "Stalled worker",
            "details": { "severity": "timed_out" }
        });
        let w_label = notice_label("subagent_watchdog_warning", &watchdog).unwrap();
        assert_eq!(w_label.name.as_deref(), Some("watchdog"));
        assert_eq!(w_label.status.as_deref(), Some("timed out"));
        assert_eq!(w_label.tone, Some(NoticeTone::Warning));
    }
}
