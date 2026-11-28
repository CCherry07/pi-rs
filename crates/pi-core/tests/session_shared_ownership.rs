use std::sync::Arc;

use pi_core::json::{
    from_str_with_max_depth, semantically_equal_with_max_depth, to_value_with_max_depth,
    to_vec_with_max_depth,
};
use pi_core::session::{
    AgentMessage, ContextEditEntry, ContextEditReplacement, ModelChangeEntry,
    ProjectedSessionEntry, ProvisionedEntry, SessionEntry, SessionRecord,
};
use pi_core::{ContentBlock, CustomMessage, CustomMessageContent, Message, ToolCall};
use serde::Serialize;
use serde_json::{Value, json};

const DEEP_VALUE_DEPTH: usize = 512;
const DEEP_MESSAGE_MAX_DEPTH: usize = DEEP_VALUE_DEPTH + 8;

fn nested_value(depth: usize) -> Value {
    from_str_with_max_depth(
        &format!("{}0{}", "[".repeat(depth), "]".repeat(depth)),
        depth,
    )
    .unwrap()
}

fn custom_tool_message(argument_depth: usize) -> Message {
    Message::custom(CustomMessage {
        custom_type: "depth-boundary".into(),
        content: CustomMessageContent::Blocks(vec![ContentBlock::ToolCall(ToolCall::new(
            "call-depth",
            "depth_tool",
            nested_value(argument_depth),
        ))]),
        display: false,
        details: None,
        timestamp_ms: 1,
    })
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct OwnedProvisionedEntry<'a> {
    id: &'a str,
    #[serde(flatten)]
    entry: &'a SessionEntry,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct OwnedSessionRecord<'a> {
    id: &'a str,
    seq: u64,
    parent_id: Option<&'a str>,
    #[serde(rename = "timestamp", with = "pi_core::session::iso_timestamp_ms")]
    timestamp_ms: i64,
    #[serde(flatten)]
    entry: &'a SessionEntry,
}

#[test]
fn shared_entry_and_record_serialize_as_existing_flattened_wire() {
    let entry = SessionEntry::ModelChange(ModelChangeEntry {
        provider: "anthropic".into(),
        model_id: "claude-sonnet".into(),
    });
    let owned_provisioned = serde_json::to_vec(&OwnedProvisionedEntry {
        id: "entry-1",
        entry: &entry,
    })
    .unwrap();
    let owned_record = serde_json::to_vec(&OwnedSessionRecord {
        id: "entry-1",
        seq: 7,
        parent_id: Some("entry-0"),
        timestamp_ms: 1,
        entry: &entry,
    })
    .unwrap();

    let entry = Arc::new(entry);
    let provisioned = ProvisionedEntry {
        id: "entry-1".into(),
        entry: Arc::clone(&entry),
    };
    let record = SessionRecord {
        id: "entry-1".into(),
        seq: 7,
        parent_id: Some("entry-0".into()),
        timestamp_ms: 1,
        entry,
    };

    assert_eq!(serde_json::to_vec(&provisioned).unwrap(), owned_provisioned);
    assert_eq!(serde_json::to_vec(&record).unwrap(), owned_record);
}

#[test]
fn provisioned_and_record_views_share_the_entry_allocation() {
    let entry = Arc::new(SessionEntry::ModelChange(ModelChangeEntry {
        provider: "anthropic".into(),
        model_id: "claude-sonnet".into(),
    }));
    let record = Arc::new(SessionRecord {
        id: "entry-1".into(),
        seq: 1,
        parent_id: None,
        timestamp_ms: 1,
        entry: Arc::clone(&entry),
    });

    let provisioned = record.provisioned();
    let projected = ProjectedSessionEntry {
        source_entry: Arc::clone(&record),
        messages: Vec::new(),
    };

    assert!(Arc::ptr_eq(&entry, &record.entry));
    assert!(Arc::ptr_eq(&record.entry, &provisioned.entry));
    assert!(Arc::ptr_eq(&record, &projected.source_entry));
}

#[test]
fn deep_custom_message_round_trips_without_recursive_content_or_details_clone() {
    std::thread::Builder::new()
        .stack_size(2 * 1024 * 1024)
        .spawn(|| {
            let message =
                CustomMessage {
                    custom_type: "deep-extension".into(),
                    content: CustomMessageContent::Blocks(vec![ContentBlock::ToolCall(
                        ToolCall::new("call-1", "deep_tool", nested_value(DEEP_VALUE_DEPTH)),
                    )]),
                    display: true,
                    details: Some(nested_value(DEEP_VALUE_DEPTH)),
                    timestamp_ms: 41,
                };

            let entry =
                SessionEntry::clone_custom_message(&message, DEEP_MESSAGE_MAX_DEPTH).unwrap();
            let SessionEntry::CustomMessage(entry) = entry else {
                panic!("custom messages must create custom_message entries");
            };
            let rebuilt = entry
                .to_message_with_max_depth(42, DEEP_MESSAGE_MAX_DEPTH)
                .unwrap();

            let Message::Custom(rebuilt_custom) = &rebuilt else {
                panic!("custom_message entries must rebuild custom messages");
            };
            assert_eq!(rebuilt_custom.timestamp_ms, 42);
            assert!(
                semantically_equal_with_max_depth(
                    rebuilt_custom.details.as_ref().unwrap(),
                    message.details.as_ref().unwrap(),
                    DEEP_VALUE_DEPTH,
                )
                .unwrap()
            );

            let Message::User(projected) = rebuilt
                .into_provider_message_with_max_depth(DEEP_MESSAGE_MAX_DEPTH)
                .unwrap()
            else {
                panic!("custom messages must project to provider user messages");
            };
            let ContentBlock::ToolCall(projected_call) = &projected.content[0] else {
                panic!("the tool call block must be preserved");
            };
            let CustomMessageContent::Blocks(original_blocks) = &message.content else {
                panic!("the fixture uses block content");
            };
            let ContentBlock::ToolCall(original_call) = &original_blocks[0] else {
                panic!("the fixture uses a tool call");
            };
            assert!(
                semantically_equal_with_max_depth(
                    &projected_call.arguments,
                    &original_call.arguments,
                    DEEP_VALUE_DEPTH,
                )
                .unwrap()
            );
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn shared_custom_provider_projection_accepts_512_and_rejects_513() {
    std::thread::Builder::new()
        .stack_size(2 * 1024 * 1024)
        .spawn(|| {
            // The projected blocks array and tool-call object contribute two containers.
            let accepted = custom_tool_message(510);
            let accepted_owner = accepted.clone();
            let Message::Custom(shared) = &accepted else {
                panic!("the fixture must be custom");
            };
            assert_eq!(Arc::strong_count(shared), 2);
            assert!(accepted.into_provider_message_with_max_depth(512).is_ok());
            drop(accepted_owner);

            let rejected = custom_tool_message(511);
            let rejected_owner = rejected.clone();
            let Message::Custom(shared) = &rejected else {
                panic!("the fixture must be custom");
            };
            assert_eq!(Arc::strong_count(shared), 2);
            let error = rejected
                .into_provider_message_with_max_depth(512)
                .unwrap_err();
            assert!(error.to_string().contains("limit of 512"));
            drop(rejected_owner);
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn custom_message_to_agent_conversion_accepts_512_and_rejects_513() {
    std::thread::Builder::new()
        .stack_size(2 * 1024 * 1024)
        .spawn(|| {
            // The custom-message object, blocks array, and tool-call object contribute three
            // containers around the argument value.
            let accepted =
                AgentMessage::from_message_with_max_depth(custom_tool_message(509), 512).unwrap();
            assert_eq!(accepted.role(), "custom");

            let error = AgentMessage::from_message_with_max_depth(custom_tool_message(510), 512)
                .unwrap_err();
            assert!(error.to_string().contains("limit of 512"));
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn borrowed_custom_content_clone_accepts_512_and_rejects_513() {
    std::thread::Builder::new()
        .stack_size(2 * 1024 * 1024)
        .spawn(|| {
            // The content wrapper contributes two containers (the blocks array and tool-call
            // object), so these fixtures exercise exact total wire depths 512 and 513.
            let accepted = CustomMessageContent::Blocks(vec![ContentBlock::ToolCall(
                ToolCall::new("accepted", "depth", nested_value(510)),
            )]);
            let rejected = CustomMessageContent::Blocks(vec![ContentBlock::ToolCall(
                ToolCall::new("rejected", "depth", nested_value(511)),
            )]);

            let blocks = accepted.to_blocks_with_max_depth(512).unwrap();
            assert_eq!(blocks.len(), 1);
            assert!(rejected.to_blocks_with_max_depth(512).is_err());
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn deep_context_edit_preserves_unknown_message_extensions() {
    std::thread::Builder::new()
        .stack_size(2 * 1024 * 1024)
        .spawn(|| {
            let mut raw = json!({
                "role": "assistant",
                "content": [{"type": "text", "text": "before"}],
                "api": "test-api",
                "provider": "test-provider",
                "model": "test-model",
                "usage": {
                    "input": 1,
                    "output": 2,
                    "cacheRead": 3,
                    "cacheWrite": 4,
                    "totalTokens": 10,
                    "cost": {
                        "input": 0.1,
                        "output": 0.2,
                        "cacheRead": 0.3,
                        "cacheWrite": 0.4,
                        "total": 1.0
                    }
                },
                "stopReason": "stop",
                "timestamp": 7,
                "providerExtension": {"trace": "keep-me"}
            });
            raw.as_object_mut().unwrap().insert(
                "unknownDeepExtension".into(),
                nested_value(DEEP_VALUE_DEPTH),
            );
            let bytes = to_vec_with_max_depth(&raw, DEEP_MESSAGE_MAX_DEPTH).unwrap();
            let len = bytes.len();
            let message = AgentMessage::from_shared_raw_json_with_max_depth(
                Arc::new(bytes),
                0..len,
                DEEP_MESSAGE_MAX_DEPTH,
            )
            .unwrap();
            let edit = ContextEditEntry {
                target_id: "entry-1".into(),
                replacement: Some(ContextEditReplacement {
                    content: CustomMessageContent::Text("after".into()),
                }),
            };

            let edited = edit
                .apply_with_max_depth(&message, DEEP_MESSAGE_MAX_DEPTH)
                .unwrap()
                .unwrap();
            assert!(!edited.shares_replay_source_with(&message));

            let mut edited_value =
                to_value_with_max_depth(&edited, DEEP_MESSAGE_MAX_DEPTH).unwrap();
            assert_eq!(
                edited_value["content"],
                json!([{"type": "text", "text": "after"}])
            );
            assert_eq!(
                edited_value["providerExtension"],
                json!({"trace": "keep-me"})
            );
            let preserved = edited_value
                .as_object_mut()
                .unwrap()
                .remove("unknownDeepExtension")
                .unwrap();
            assert!(
                semantically_equal_with_max_depth(
                    &preserved,
                    &nested_value(DEEP_VALUE_DEPTH),
                    DEEP_VALUE_DEPTH,
                )
                .unwrap()
            );
        })
        .unwrap()
        .join()
        .unwrap();
}
