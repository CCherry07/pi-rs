use std::sync::Arc;

use pi_core::json::parse_raw_value;
use pi_core::session::{
    AgentMessage, ContextEditEntry, ContextEditReplacement, ProvisionedEntry, SessionEntry,
    SessionRecord,
};
use pi_core::{
    AnyModelSpec, ContentBlock, CustomMessageContent, Message, StreamEvent, TextContent, ToolCall,
    ToolDeclaration,
};
use serde_json::value::RawValue;

fn assert_raw(_: &Arc<RawValue>) {}

#[test]
fn public_open_fields_are_shared_raw_values() {
    let raw = parse_raw_value(br#"{ "n" : 1e+02, "n" : 2 }"#).unwrap();
    let call = ToolCall::new("call", "lookup", Arc::clone(&raw));
    let declaration = ToolDeclaration {
        name: "lookup".into(),
        description: "lookup".into(),
        parameters: Arc::clone(&raw),
        constrained_sampling: None,
    };
    assert_raw(&call.arguments);
    assert_raw(&declaration.parameters);
    assert!(Arc::ptr_eq(&raw, &call.arguments));
    assert!(
        serde_json::to_string(&call)
            .unwrap()
            .contains(r#"{ "n" : 1e+02, "n" : 2 }"#)
    );
}

#[test]
fn tagged_core_values_accept_raw_open_fields() {
    let event: StreamEvent =
        serde_json::from_str(r#"{"type":"metadata","patch":{"diagnostics":[{"vendor":1}]}}"#)
            .unwrap();
    let StreamEvent::Metadata { patch } = event else {
        panic!("metadata event")
    };
    assert_eq!(patch.diagnostics.unwrap()[0].get(), r#"{"vendor":1}"#);

    let model: AnyModelSpec = serde_json::from_str(
        r#"{"type":"chat","provider":"p","id":"m","name":"M","api":"a","baseUrl":null,"reasoning":false,"input":["text"],"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0},"contextWindow":1,"maxTokens":1,"compat":{"vendor":2}}"#,
    )
    .unwrap();
    let AnyModelSpec::Chat(model) = model else {
        panic!("chat model")
    };
    assert_eq!(model.compat.unwrap().get(), r#"{"vendor":2}"#);

    let entry: SessionEntry =
        serde_json::from_str(r#"{"type":"custom","customType":"demo","data":{"vendor":3}}"#)
            .unwrap();
    let SessionEntry::Custom(custom) = entry else {
        panic!("custom session entry")
    };
    assert_eq!(custom.data.unwrap().get(), r#"{"vendor":3}"#);

    let provisioned: ProvisionedEntry = serde_json::from_str(
        r#"{"id":"p1","type":"custom","customType":"demo","data":{"vendor":4}}"#,
    )
    .unwrap();
    assert_eq!(provisioned.id, "p1");

    let record: SessionRecord = serde_json::from_str(
        r#"{"id":"e1","seq":1,"parentId":null,"timestamp":"2026-01-01T00:00:00Z","type":"message","message":{"role":"user","content":"hello","timestamp":1,"vendor":{"n":1e+02}}}"#,
    )
    .unwrap();
    assert_eq!(record.id, "e1");
    assert!(
        serde_json::to_string(&record)
            .unwrap()
            .contains(r#""vendor":{"n":1e+02}"#)
    );
}

#[test]
fn session_rewrite_preserves_raw_unknown_keys_and_rejects_duplicate_targets() {
    let message = AgentMessage::custom(
        parse_raw_value(br#"{"role":"plugin.event","content":"before","vendor":{"n":1e+02}}"#)
            .unwrap(),
    )
    .unwrap();
    let edit = ContextEditEntry {
        target_id: "entry".into(),
        replacement: Some(ContextEditReplacement {
            content: CustomMessageContent::Text("after".into()),
        }),
    };
    let edited = edit.apply(&message).unwrap().unwrap();
    assert_eq!(
        serde_json::to_string(&edited).unwrap(),
        r#"{"role":"plugin.event","content":"after","vendor":{"n":1e+02}}"#
    );

    let duplicate = AgentMessage::custom(
        parse_raw_value(br#"{"role":"plugin.event","content":"first","content":"second"}"#)
            .unwrap(),
    )
    .unwrap();
    assert!(edit.apply(&duplicate).is_err());
}

#[test]
fn display_text_uses_the_last_pi_rs_member() {
    let message = AgentMessage::custom(
        parse_raw_value(
            br#"{"role":"user","content":"shown","timestamp":1,"piRs":{"displayText":"first"},"piRs":{"displayText":"last"}}"#,
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(message.display_text(), Some("last"));
}

#[test]
fn replay_and_context_edit_preserve_unknown_raw_extensions() {
    let original = parse_raw_value(
        br#"{"role":"user","content":"before","timestamp":1,"vendor":{"n":1e+02,"n":2}}"#,
    )
    .unwrap();
    let message = AgentMessage::custom(original).unwrap();
    assert!(matches!(message.as_standard(), Some(Message::User(_))));
    let edited = ContextEditEntry {
        target_id: "entry".into(),
        replacement: Some(ContextEditReplacement {
            content: CustomMessageContent::Blocks(vec![ContentBlock::Text(TextContent::new(
                "after",
            ))]),
        }),
    }
    .apply(&message)
    .unwrap()
    .unwrap();
    assert_eq!(
        serde_json::to_string(&edited).unwrap(),
        r#"{"role":"user","content":[{"type":"text","text":"after"}],"timestamp":1,"vendor":{"n":1e+02,"n":2}}"#
    );
}
