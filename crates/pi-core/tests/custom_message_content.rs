use pi_core::{ContentBlock, CustomMessageContent};

#[test]
fn text_and_block_content_decode_from_json_text() {
    let text: CustomMessageContent = serde_json::from_str(r#""plain""#).unwrap();
    assert_eq!(text, CustomMessageContent::Text("plain".into()));

    let blocks: CustomMessageContent =
        serde_json::from_str(r#"[{"type":"text","text":"edited context"}]"#).unwrap();
    assert!(matches!(
        &blocks,
        CustomMessageContent::Blocks(items)
            if matches!(items.as_slice(), [ContentBlock::Text(text)] if text.text == "edited context")
    ));
}

#[test]
fn context_edit_replacement_with_blocks_decodes_inside_an_entry() {
    let entry: pi_core::session::ContextEditEntry = serde_json::from_str(
        r#"{"targetId":"a","replacement":{"content":[{"type":"text","text":"edited"}]}}"#,
    )
    .unwrap();
    assert!(entry.replacement.is_some());
}
