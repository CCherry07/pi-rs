//! Durable context initialization without importing ancestor configuration or usage.

use pi_core::Message;
use serde::{Deserialize, Serialize};

use crate::history::{AgentMessage, SessionEntry, SharedSessionRecord};

pub const CUSTOM_TYPE: &str = "pi.isolated_context";
pub const ORIGIN_CUSTOM_TYPE: &str = "pi.isolated_origin";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IsolatedContextSeed {
    pub parent_session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_entry_id: Option<String>,
    pub messages: Vec<AgentMessage>,
}

/// The immutable context inherited when an isolated child was created.
/// This is separate from the child's own messages and survives later compaction.
#[derive(Debug, Clone)]
pub struct InheritedSessionContext {
    pub parent_session_id: String,
    /// Older seeds did not record the parent entry boundary.
    pub parent_entry_id: Option<String>,
    pub snapshot_entry_id: String,
    pub messages: Vec<AgentMessage>,
}

impl crate::history::SessionDocument {
    /// Immediate parent identity for an isolated session, including fresh children.
    pub fn isolated_parent_session_id(
        &self,
    ) -> Result<Option<String>, crate::history::HistoryError> {
        Ok(self.branch()?.into_iter().find_map(|record| {
            if let Some(seed) = read_seed(record.entry.as_ref()) {
                return Some(seed.parent_session_id);
            }
            let SessionEntry::Custom(custom) = record.entry.as_ref() else {
                return None;
            };
            (custom.custom_type == ORIGIN_CUSTOM_TYPE).then_some(())?;
            custom
                .data
                .as_ref()?
                .get("parentSessionId")?
                .as_str()
                .map(str::to_owned)
        }))
    }

    pub fn inherited_context(
        &self,
    ) -> Result<Option<InheritedSessionContext>, crate::history::HistoryError> {
        Ok(self.branch()?.into_iter().find_map(|record| {
            let seed = read_seed(record.entry.as_ref())?;
            Some(InheritedSessionContext {
                parent_session_id: seed.parent_session_id,
                parent_entry_id: seed.parent_entry_id,
                snapshot_entry_id: record.id.clone(),
                messages: seed.messages,
            })
        }))
    }
}

pub fn is_seed(entry: &SessionEntry) -> bool {
    matches!(entry, SessionEntry::Custom(custom) if custom.custom_type == CUSTOM_TYPE)
}

pub(crate) fn read_seed(entry: &SessionEntry) -> Option<IsolatedContextSeed> {
    let SessionEntry::Custom(custom) = entry else {
        return None;
    };
    if custom.custom_type != CUSTOM_TYPE {
        return None;
    }
    let encoded = pi_core::json::to_vec_with_max_depth(
        custom.data.as_ref()?,
        crate::history::SESSION_JSON_MAX_DEPTH,
    )
    .ok()?;
    pi_core::json::from_slice_with_max_depth(&encoded, crate::history::SESSION_JSON_MAX_DEPTH).ok()
}

/// MessageEnd persistence is awaited before tool dispatch. Even if earlier
/// siblings have finished, the last non-result message is the requesting
/// assistant. Excluding that entire batch gives every sibling the same prefix.
pub fn fork_entries<'a>(
    entries: &'a [SharedSessionRecord],
    active_request: Option<&Message>,
) -> &'a [SharedSessionRecord] {
    if let Some(Message::Assistant(assistant)) = active_request
        && !assistant.tool_calls().is_empty()
        && let Some(index) = entries.iter().rposition(|record| {
            matches!(
                record.entry.as_ref(),
                SessionEntry::Message(entry)
                    if matches!(
                        entry.message.as_standard(),
                        Some(Message::Assistant(value)) if pi_core::json::semantically_equal_with_max_depth(
                            value.as_ref(), assistant.as_ref(), crate::history::SESSION_JSON_MAX_DEPTH
                        ).expect("isolated fork messages pass bounded admission")
                    )
            )
        })
    {
        return &entries[..index];
    }
    entries
}

/// Keeps complete user-originated turns so a truncated fork never begins with
/// an assistant message or a tool result detached from its request.
pub fn retain_recent_turns(messages: Vec<AgentMessage>, turns: Option<usize>) -> Vec<AgentMessage> {
    let Some(turns) = turns else {
        return messages;
    };
    debug_assert!(turns > 0);
    let start = messages
        .iter()
        .enumerate()
        .rev()
        .filter(|(_, message)| matches!(message.role(), "user" | "bashExecution" | "custom"))
        .nth(turns.saturating_sub(1))
        .map(|(index, _)| index)
        .unwrap_or(0);
    messages.into_iter().skip(start).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn older_seed_without_parent_boundary_keeps_the_snapshot() {
        let directory = tempfile::tempdir().unwrap();
        let log = crate::history::SessionStore::create(
            directory.path().join("child.jsonl"),
            crate::history::SessionHeader::new("child", directory.path()),
        )
        .unwrap();
        let record = log
            .append_session_record(SessionEntry::Custom(crate::history::CustomEntry {
                custom_type: CUSTOM_TYPE.into(),
                data: Some(serde_json::json!({
                    "parentSessionId": "parent",
                    "messages": [],
                })),
            }))
            .unwrap();
        let document = log.load().unwrap();
        let inherited = document.inherited_context().unwrap().unwrap();
        assert_eq!(inherited.parent_session_id, "parent");
        assert_eq!(inherited.parent_entry_id, None);
        assert_eq!(inherited.snapshot_entry_id, record.id);
        assert!(inherited.messages.is_empty());
        assert_eq!(
            document.isolated_parent_session_id().unwrap().as_deref(),
            Some("parent")
        );
    }

    #[test]
    fn recent_turns_start_at_a_user_boundary_and_keep_complete_groups() {
        let user = |text| {
            AgentMessage::from_message_with_max_depth(
                Message::User(pi_core::UserMessage::text(text, 0)),
                crate::history::SESSION_JSON_MAX_DEPTH,
            )
            .unwrap()
        };
        let note =
            |text| AgentMessage::custom(serde_json::json!({"role":"note","text":text})).unwrap();
        let messages = vec![
            note("leading context"),
            user("one"),
            note("answer one"),
            user("two"),
            note("answer two"),
            user("three"),
            note("answer three"),
        ];
        assert_eq!(retain_recent_turns(messages.clone(), None), messages);
        assert_eq!(
            retain_recent_turns(messages.clone(), Some(2)),
            messages[3..]
        );
        assert_eq!(retain_recent_turns(messages.clone(), Some(9)), messages);
    }
}
