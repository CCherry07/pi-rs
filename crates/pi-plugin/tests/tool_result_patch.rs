use pi_core::json::parse_raw_value;
use pi_plugin::{ToolResult, ToolResultPatch};

#[test]
fn content_replacement_invalidates_stale_structured_output() {
    let mut result = ToolResult::text("original");
    result.structured_content = Some(parse_raw_value(br#"{"value":"original"}"#).unwrap());
    ToolResultPatch {
        content: Some(ToolResult::text("changed").content),
        ..Default::default()
    }
    .apply(&mut result);
    assert_eq!(result.content, ToolResult::text("changed").content);
    assert!(result.structured_content.is_none());
}

#[test]
fn explicit_structured_replacement_wins_and_metadata_only_patches_keep_it() {
    let mut result = ToolResult::text("original");
    result.structured_content = Some(parse_raw_value(br#"{"value":"original"}"#).unwrap());
    ToolResultPatch {
        content: Some(ToolResult::text("changed").content),
        structured_content: Some(parse_raw_value(br#"{"value":"changed"}"#).unwrap()),
        ..Default::default()
    }
    .apply(&mut result);
    ToolResultPatch {
        details: Some(parse_raw_value(br#"{"ui":"only"}"#).unwrap()),
        ..Default::default()
    }
    .apply(&mut result);
    assert!(
        result
            .structured_content
            .as_ref()
            .is_some_and(|document| { document.get() == r#"{"value":"changed"}"# })
    );
}
