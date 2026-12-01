use std::sync::Arc;

use pi_core::json::parse_raw_value;
use pi_core::session::{
    AgentMessage, ContextEditEntry, ContextEditReplacement, ModelChangeEntry,
    ProjectedSessionEntry, ProvisionedEntry, SessionEntry, SessionRecord,
};
use pi_core::{ContentBlock, CustomMessage, CustomMessageContent, Message, ToolCall};
use serde::Serialize;
use serde_json::value::RawValue;

const DEEP_VALUE_DEPTH: usize = 512;

fn nested_document(depth: usize) -> Arc<RawValue> {
    parse_raw_value(format!("{}0{}", "[".repeat(depth), "]".repeat(depth)).as_bytes()).unwrap()
}

#[test]
fn serde_agent_message_preserves_raw_extension_bytes() {
    let raw = br#"{"role":"extension","unknown" : { "x" : 1, "x" : 2 }}"#;

    let message: AgentMessage = serde_json::from_slice(raw).unwrap();

    assert_eq!(message.as_custom().unwrap().get().as_bytes(), raw);
}

fn custom_tool_message(argument_depth: usize) -> Message {
    Message::custom(CustomMessage {
        custom_type: "depth-boundary".into(),
        content: CustomMessageContent::Blocks(vec![ContentBlock::ToolCall(ToolCall::new(
            "call-depth",
            "depth_tool",
            nested_document(argument_depth),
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
        raw: None,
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
        raw: None,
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
                        ToolCall::new("call-1", "deep_tool", nested_document(DEEP_VALUE_DEPTH)),
                    )]),
                    display: true,
                    details: Some(nested_document(DEEP_VALUE_DEPTH)),
                    timestamp_ms: 41,
                };

            let entry = SessionEntry::clone_custom_message(&message);
            let SessionEntry::CustomMessage(entry) = entry else {
                panic!("custom messages must create custom_message entries");
            };
            let rebuilt = entry.to_message(42);

            let Message::Custom(rebuilt_custom) = &rebuilt else {
                panic!("custom_message entries must rebuild custom messages");
            };
            assert_eq!(rebuilt_custom.timestamp_ms, 42);
            assert_eq!(
                rebuilt_custom.details.as_ref().unwrap().get(),
                message.details.as_ref().unwrap().get()
            );

            let Message::User(projected) = rebuilt.into_provider_message() else {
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
            assert_eq!(
                projected_call.arguments.get(),
                original_call.arguments.get()
            );
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn shared_custom_provider_projection_accepts_deep_raw_arguments() {
    std::thread::Builder::new()
        .stack_size(2 * 1024 * 1024)
        .spawn(|| {
            let accepted = custom_tool_message(510);
            let accepted_owner = accepted.clone();
            let Message::Custom(shared) = &accepted else {
                panic!("the fixture must be custom");
            };
            assert_eq!(Arc::strong_count(shared), 2);
            assert!(matches!(accepted.into_provider_message(), Message::User(_)));
            drop(accepted_owner);

            let deeper = custom_tool_message(4_096);
            let deeper_owner = deeper.clone();
            let Message::Custom(shared) = &deeper else {
                panic!("the fixture must be custom");
            };
            assert_eq!(Arc::strong_count(shared), 2);
            assert!(matches!(deeper.into_provider_message(), Message::User(_)));
            drop(deeper_owner);
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn custom_message_to_agent_conversion_accepts_deep_raw_arguments() {
    std::thread::Builder::new()
        .stack_size(2 * 1024 * 1024)
        .spawn(|| {
            let accepted = AgentMessage::from_message(custom_tool_message(509)).unwrap();
            assert_eq!(accepted.role(), "custom");

            let deeper = AgentMessage::from_message(custom_tool_message(4_096)).unwrap();
            assert_eq!(deeper.role(), "custom");
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn borrowed_custom_content_clone_is_depth_independent_for_raw_arguments() {
    std::thread::Builder::new()
        .stack_size(2 * 1024 * 1024)
        .spawn(|| {
            let accepted = CustomMessageContent::Blocks(vec![ContentBlock::ToolCall(
                ToolCall::new("accepted", "depth", nested_document(510)),
            )]);
            let deeper = CustomMessageContent::Blocks(vec![ContentBlock::ToolCall(ToolCall::new(
                "deeper",
                "depth",
                nested_document(4_096),
            ))]);

            let blocks = accepted.to_blocks();
            assert_eq!(blocks.len(), 1);
            assert_eq!(deeper.to_blocks().len(), 1);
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
            let nested = nested_document(DEEP_VALUE_DEPTH);
            let bytes = format!(
                concat!(
                    r#"{{"role":"assistant","content":[{{"type":"text","text":"before"}}],"#,
                    r#""api":"test-api","provider":"test-provider","model":"test-model","#,
                    r#""usage":{{"input":1,"output":2,"cacheRead":3,"cacheWrite":4,"totalTokens":10,"#,
                    r#""cost":{{"input":0.1,"output":0.2,"cacheRead":0.3,"cacheWrite":0.4,"total":1.0}}}},"#,
                    r#""stopReason":"stop","timestamp":7,"providerExtension":{{"trace":"keep-me"}},"#,
                    r#""unknownDeepExtension":{}}}"#
                ),
                nested.get()
            )
            .into_bytes();
            let len = bytes.len();
            let message = AgentMessage::from_shared_raw_json(Arc::from(bytes), 0..len).unwrap();
            let edit = ContextEditEntry {
                target_id: "entry-1".into(),
                replacement: Some(ContextEditReplacement {
                    content: CustomMessageContent::Text("after".into()),
                }),
            };

            let edited = edit.apply(&message).unwrap().unwrap();
            assert!(!edited.shares_replay_source_with(&message));

            let edited = serde_json::to_string(&edited).unwrap();
            assert!(edited.contains(r#""content":[{"type":"text","text":"after"}]"#));
            assert!(edited.contains(r#""providerExtension":{"trace":"keep-me"}"#));
            assert!(edited.contains(&format!(r#""unknownDeepExtension":{}"#, nested.get())));
        })
        .unwrap()
        .join()
        .unwrap();
}
