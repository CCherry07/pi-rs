//! Reasoning replay encoding/decoding for `openai-completions`, matching
//! `legacy/pi/packages/ai/src/api/openai-completions-reasoning.ts`.

use pi_core::{ThinkingContent, ToolCall};
use serde_json::{Value, json};

/// Assistant message fields that carry plain reasoning text, in stream preference order.
pub(crate) const OPENAI_COMPLETIONS_REASONING_FIELDS: [&str; 3] =
    ["reasoning_content", "reasoning", "reasoning_text"];

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum CompletionsThinkingSignature {
    Field(String),
    Details(Vec<Value>),
    Opaque {
        field: Option<String>,
        opaque: String,
    },
}

pub(crate) fn is_reasoning_field(field: &str) -> bool {
    OPENAI_COMPLETIONS_REASONING_FIELDS.contains(&field)
}

pub(crate) fn decode_thinking_signature(
    signature: Option<&str>,
) -> Option<CompletionsThinkingSignature> {
    let signature = signature.filter(|value| !value.is_empty())?;
    if is_reasoning_field(signature) {
        return Some(CompletionsThinkingSignature::Field(signature.to_string()));
    }
    match signature.as_bytes().first().copied() {
        Some(b'[') => decode_details_signature(signature),
        Some(b'{') => decode_opaque_signature(signature),
        _ => None,
    }
}

pub(crate) fn encode_thinking_signature(signature: &CompletionsThinkingSignature) -> String {
    match signature {
        CompletionsThinkingSignature::Field(field) => field.clone(),
        CompletionsThinkingSignature::Details(details) => {
            serde_json::to_string(details).unwrap_or_default()
        }
        CompletionsThinkingSignature::Opaque { field, opaque } => {
            let mut obj = serde_json::Map::new();
            if let Some(field) = field {
                obj.insert("field".to_string(), Value::String(field.clone()));
            }
            obj.insert(
                "reasoning_opaque".to_string(),
                Value::String(opaque.clone()),
            );
            Value::Object(obj).to_string()
        }
    }
}

fn decode_details_signature(signature: &str) -> Option<CompletionsThinkingSignature> {
    let Value::Array(items) = serde_json::from_str::<Value>(signature).ok()? else {
        return None;
    };
    if !items.is_empty() && items.iter().all(is_openai_reasoning_detail) {
        Some(CompletionsThinkingSignature::Details(items))
    } else {
        None
    }
}

fn decode_opaque_signature(signature: &str) -> Option<CompletionsThinkingSignature> {
    let Value::Object(map) = serde_json::from_str::<Value>(signature).ok()? else {
        return None;
    };
    let opaque = map
        .get("reasoning_opaque")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())?
        .to_string();
    match map.get("field") {
        None | Some(Value::Null) => Some(CompletionsThinkingSignature::Opaque {
            field: None,
            opaque,
        }),
        Some(Value::String(field)) if is_reasoning_field(field) => {
            Some(CompletionsThinkingSignature::Opaque {
                field: Some(field.clone()),
                opaque,
            })
        }
        _ => None,
    }
}

fn has_valid_common_fields(map: &serde_json::Map<String, Value>) -> bool {
    let valid_id = matches!(
        map.get("id"),
        None | Some(Value::Null) | Some(Value::String(_))
    );
    let valid_format = matches!(map.get("format"), None | Some(Value::String(_)));
    let valid_index = matches!(map.get("index"), None | Some(Value::Number(_)));
    valid_id && valid_format && valid_index
}

pub(crate) fn is_openai_reasoning_detail(detail: &Value) -> bool {
    let Some(map) = detail.as_object() else {
        return false;
    };
    if !has_valid_common_fields(map) {
        return false;
    }
    match map.get("type").and_then(Value::as_str) {
        Some("reasoning.summary") => map.get("summary").is_some_and(Value::is_string),
        Some("reasoning.encrypted") => map.get("data").is_some_and(Value::is_string),
        Some("reasoning.text") => {
            map.get("text").is_some_and(Value::is_string)
                && matches!(
                    map.get("signature"),
                    None | Some(Value::Null) | Some(Value::String(_))
                )
        }
        _ => false,
    }
}

/// Validates a streamed `reasoning_details` delta, normalizing signature-only `reasoning.text`
/// deltas to `text: ""`.
pub(crate) fn parse_openai_reasoning_detail(detail: &Value) -> Option<Value> {
    if is_openai_reasoning_detail(detail) {
        return Some(detail.clone());
    }
    let map = detail.as_object()?;
    if has_valid_common_fields(map)
        && map.get("type").and_then(Value::as_str) == Some("reasoning.text")
        && matches!(map.get("text"), None | Some(Value::Null))
        && map
            .get("signature")
            .and_then(Value::as_str)
            .is_some_and(|sig| !sig.is_empty())
    {
        let mut normalized = map.clone();
        normalized.insert("text".to_string(), json!(""));
        return Some(Value::Object(normalized));
    }
    None
}

/// Merges a streamed `reasoning_details` delta into the accumulated array.
pub(crate) fn append_openai_reasoning_detail(details: &mut Vec<Value>, detail: Value) {
    if let Some(last) = details.last_mut() {
        let same_index = match (last.get("index"), detail.get("index")) {
            (Some(a), Some(b)) => a == b,
            _ => true,
        };
        let is_text = last.get("type").and_then(Value::as_str) == Some("reasoning.text")
            && detail.get("type").and_then(Value::as_str) == Some("reasoning.text");
        let is_summary = last.get("type").and_then(Value::as_str) == Some("reasoning.summary")
            && detail.get("type").and_then(Value::as_str) == Some("reasoning.summary");
        if same_index
            && is_text
            && let (Some(last_obj), Some(next_obj)) = (last.as_object_mut(), detail.as_object())
        {
            let extra = next_obj
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if let Some(Value::String(text)) = last_obj.get_mut("text") {
                text.push_str(extra);
            }
            if let Some(sig) = next_obj
                .get("signature")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                && last_obj
                    .get("signature")
                    .and_then(Value::as_str)
                    .is_none_or(str::is_empty)
            {
                last_obj.insert("signature".to_string(), Value::String(sig.to_string()));
            }
            fill_missing_common_fields(last_obj, next_obj);
            return;
        }
        if same_index
            && is_summary
            && let (Some(last_obj), Some(next_obj)) = (last.as_object_mut(), detail.as_object())
        {
            let extra = next_obj
                .get("summary")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if let Some(Value::String(summary)) = last_obj.get_mut("summary") {
                summary.push_str(extra);
            }
            fill_missing_common_fields(last_obj, next_obj);
            return;
        }
    }
    details.push(detail);
}

fn fill_missing_common_fields(
    target: &mut serde_json::Map<String, Value>,
    source: &serde_json::Map<String, Value>,
) {
    if matches!(target.get("id"), None | Some(Value::Null))
        && let Some(id) = source.get("id")
        && !id.is_null()
    {
        target.insert("id".to_string(), id.clone());
    }
    if target
        .get("format")
        .and_then(Value::as_str)
        .is_none_or(str::is_empty)
        && let Some(format) = source.get("format").filter(|v| !v.is_null())
    {
        target.insert("format".to_string(), format.clone());
    }
    if target.get("index").is_none()
        && let Some(index) = source.get("index")
    {
        target.insert("index".to_string(), index.clone());
    }
}

pub(crate) fn decode_legacy_tool_call_reasoning_detail(
    thought_signature: Option<&str>,
) -> Option<Value> {
    let raw = thought_signature?;
    if !raw.starts_with('{') {
        return None;
    }
    let parsed: Value = serde_json::from_str(raw).ok()?;
    if is_openai_reasoning_detail(&parsed)
        && parsed.get("type").and_then(Value::as_str) == Some("reasoning.encrypted")
        && parsed
            .get("id")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty())
        && parsed
            .get("data")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty())
    {
        Some(parsed)
    } else {
        None
    }
}

/// Resolves assistant-message reasoning replay metadata in Pi's priority order:
/// 1. first `reasoning_details` block (or legacy encrypted details on tool calls)
/// 2. latest Copilot `reasoning_opaque`
/// 3. allowlisted plain reasoning field on the first non-empty thinking block.
pub(crate) fn resolve_reasoning_replay(
    thinking_blocks: &[&ThinkingContent],
    tool_calls: &[&ToolCall],
) -> Option<CompletionsThinkingSignature> {
    let signatures: Vec<Option<CompletionsThinkingSignature>> = thinking_blocks
        .iter()
        .map(|block| decode_thinking_signature(block.thinking_signature.as_deref()))
        .collect();
    if let Some(details) = signatures
        .iter()
        .flatten()
        .find(|sig| matches!(sig, CompletionsThinkingSignature::Details(_)))
    {
        return Some(details.clone());
    }
    let legacy_details: Vec<Value> = tool_calls
        .iter()
        .filter_map(|call| {
            decode_legacy_tool_call_reasoning_detail(call.thought_signature.as_deref())
        })
        .collect();
    if !legacy_details.is_empty() {
        return Some(CompletionsThinkingSignature::Details(legacy_details));
    }
    if let Some(opaque) = signatures
        .iter()
        .rev()
        .flatten()
        .find(|sig| matches!(sig, CompletionsThinkingSignature::Opaque { .. }))
    {
        return Some(opaque.clone());
    }
    let first_non_empty = thinking_blocks
        .iter()
        .position(|block| !block.thinking.trim().is_empty())?;
    match signatures.get(first_non_empty).and_then(|s| s.as_ref()) {
        Some(field @ CompletionsThinkingSignature::Field(_)) => Some(field.clone()),
        _ => None,
    }
}
