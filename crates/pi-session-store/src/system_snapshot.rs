//! Fold transcript system deltas without losing tool declarations or section order.
use std::sync::Arc;

use pi_core::session::SystemMessageSnapshot;
use pi_core::{ContentBlock, Message};
use serde::ser::SerializeMap;
use serde::{Deserialize, Serialize, Serializer};
use serde_json::value::RawValue;

use super::{AgentMessage, HistoryError};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawToolDeltas {
    #[serde(default)]
    tools_added: Option<Vec<Arc<RawValue>>>,
    #[serde(default)]
    tools_removed: Option<Vec<Arc<RawValue>>>,
}

#[derive(Deserialize)]
struct ToolName {
    name: String,
}

struct Sections<'a>(&'a [(String, String)]);

impl Serialize for Sections<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for (name, value) in self.0 {
            map.serialize_entry(name, value)?;
        }
        map.end()
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Snapshot<'a> {
    role: &'static str,
    content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    sections: Option<Sections<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools_added: Option<&'a [Arc<RawValue>]>,
    timestamp: i64,
}

fn deserialize_raw<T: serde::de::DeserializeOwned>(raw: &RawValue) -> Result<T, HistoryError> {
    let mut deserializer = serde_json::Deserializer::from_str(raw.get());
    deserializer.disable_recursion_limit();
    let value = T::deserialize(&mut deserializer)
        .map_err(|error| HistoryError::InvalidPayload(error.to_string()))?;
    deserializer
        .end()
        .map_err(|error| HistoryError::InvalidPayload(error.to_string()))?;
    Ok(value)
}

fn tool_deltas(message: &AgentMessage) -> Result<RawToolDeltas, HistoryError> {
    let encoded = serde_json::to_vec(message)
        .map_err(|error| HistoryError::InvalidPayload(error.to_string()))?;
    let raw = pi_core::json::parse_raw_value(&encoded)
        .map_err(|error| HistoryError::InvalidPayload(error.to_string()))?;
    deserialize_raw(&raw)
}

fn tool_name(raw: &RawValue) -> Result<String, HistoryError> {
    deserialize_raw::<ToolName>(raw).map(|tool| tool.name)
}

fn remove_tool(tools: &mut Vec<Arc<RawValue>>, name: &str) -> Result<(), HistoryError> {
    let mut index = 0;
    while index < tools.len() {
        if tool_name(&tools[index])? == name {
            tools.remove(index);
        } else {
            index += 1;
        }
    }
    Ok(())
}

fn upsert_tool(tools: &mut Vec<Arc<RawValue>>, tool: Arc<RawValue>) -> Result<(), HistoryError> {
    let name = tool_name(&tool)?;
    for existing in tools.iter_mut() {
        if tool_name(existing)? == name {
            *existing = tool;
            return Ok(());
        }
    }
    tools.push(tool);
    Ok(())
}

pub fn current_system_snapshot(
    messages: &[AgentMessage],
) -> Result<Option<SystemMessageSnapshot>, HistoryError> {
    let mut content = Vec::new();
    let mut sections: Vec<(String, String)> = Vec::new();
    let mut tools: Vec<Arc<RawValue>> = Vec::new();
    let mut timestamp = None;
    for agent_message in messages.iter().filter(|message| message.role() == "system") {
        let Some(Message::System(message)) = agent_message.as_standard() else {
            continue;
        };
        timestamp = timestamp.or(Some(message.timestamp_ms));
        let text = message
            .content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text(text) => Some(text.text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        if !text.is_empty() {
            content.push(text);
        }
        for (name, value) in &message.sections {
            if let Some(text) = value {
                if let Some((_, previous)) = sections.iter_mut().find(|(key, _)| key == name) {
                    *previous = text.clone();
                } else {
                    sections.push((name.clone(), text.clone()));
                }
            } else {
                sections.retain(|(key, _)| key != name);
            }
        }
        let deltas = tool_deltas(agent_message)?;
        if let Some(removed) = deltas.tools_removed {
            for tool in removed {
                let name = tool_name(&tool)?;
                remove_tool(&mut tools, &name)?;
            }
        }
        if let Some(added) = deltas.tools_added {
            for tool in added {
                upsert_tool(&mut tools, tool)?;
            }
        }
    }
    let Some(timestamp) = timestamp else {
        return Ok(None);
    };
    let snapshot = Snapshot {
        role: "system",
        content: content.join("\n\n"),
        sections: (!sections.is_empty()).then_some(Sections(&sections)),
        tools_added: (!tools.is_empty()).then_some(tools.as_slice()),
        timestamp,
    };
    let encoded: Arc<[u8]> = Arc::from(
        serde_json::to_vec(&snapshot)
            .map_err(|error| HistoryError::InvalidPayload(error.to_string()))?,
    );
    let range = 0..encoded.len();
    let message = AgentMessage::from_shared_raw_json(encoded, range)
        .map_err(|error| HistoryError::InvalidPayload(error.to_string()))?;
    SystemMessageSnapshot::new(message)
        .map(Some)
        .map_err(|error| HistoryError::InvalidPayload(error.to_string()))
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::*;

    #[test]
    fn system_snapshot_matches_actual_legacy_fold() {
        let fixture: Value = serde_json::from_str(include_str!(
            "../../pi-session/tests/fixtures/rpc-compaction-oracle.json"
        ))
        .unwrap();
        let messages: Vec<AgentMessage> =
            serde_json::from_value(fixture["systemFold"]["messages"].clone()).unwrap();
        let actual = current_system_snapshot(&messages).unwrap().unwrap();
        assert_eq!(
            serde_json::to_value(actual).unwrap(),
            fixture["systemFold"]["expected"]
        );
    }
}
