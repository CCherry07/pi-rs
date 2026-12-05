//! Cross-provider message normalization matching `legacy/pi/packages/ai/src/api/transform-messages.ts`.

use std::collections::{HashMap, HashSet};

use pi_core::{
    AssistantMessage, ContentBlock, ImageContent, Message, ModelId, ModelInput, ModelSpec,
    ProviderId, StopReason, TextContent, ToolCall, ToolCallId, ToolResultMessage,
};
use pi_utils::time::unix_timestamp_ms as now_ms;

pub const NON_VISION_USER_IMAGE_PLACEHOLDER: &str =
    "(image omitted: model does not support images)";
pub const NON_VISION_TOOL_IMAGE_PLACEHOLDER: &str =
    "(tool image omitted: model does not support images)";
pub const ERROR_TOOL_IMAGE_PLACEHOLDER: &str = "(image attached after the tool results)";

/// Target model identity used to determine whether historical thinking blocks,
/// signatures, tool-call IDs, and images can be replayed verbatim.
#[derive(Debug, Clone, Copy)]
pub struct TransformTarget<'a> {
    pub provider: &'a str,
    pub api: &'a str,
    pub model: &'a str,
    pub supports_images: bool,
}

impl<'a> TransformTarget<'a> {
    pub fn from_request(
        provider: &'a str,
        api: &'a str,
        model: &'a ModelId,
        model_spec: Option<&'a ModelSpec>,
    ) -> Self {
        let supports_images = model_spec
            .map(|spec| spec.input.contains(&ModelInput::Image))
            .unwrap_or(true);
        Self {
            provider: model_spec
                .map(|spec| spec.provider.as_str())
                .unwrap_or(provider),
            api: model_spec.map(|spec| spec.api.as_str()).unwrap_or(api),
            model: model_spec
                .map(|spec| spec.id.as_str())
                .unwrap_or(model.as_str()),
            supports_images,
        }
    }

    pub fn is_same_model(&self, assistant: &AssistantMessage) -> bool {
        assistant.provider.as_str() == self.provider
            && assistant.api == self.api
            && assistant.model.as_str() == self.model
    }
}

/// An error tool result split into text-only result blocks plus caption + images to send after
/// all `tool_result` blocks of the turn (Anthropic and Bedrock Claude reject images inside error
/// tool results).
#[derive(Debug, Clone, PartialEq)]
pub struct SplitErrorToolResult {
    pub content: Vec<ContentBlock>,
    pub caption: String,
    pub images: Vec<ImageContent>,
}

/// Split images out of an error tool result for APIs that reject non-text error tool results.
pub fn split_error_tool_result_images(msg: &ToolResultMessage) -> Option<SplitErrorToolResult> {
    if !msg.is_error {
        return None;
    }
    let images: Vec<ImageContent> = msg
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Image(image) => Some(image.clone()),
            _ => None,
        })
        .collect();
    if images.is_empty() {
        return None;
    }
    Some(SplitErrorToolResult {
        content: replace_images_with_placeholder(&msg.content, ERROR_TOOL_IMAGE_PLACEHOLDER),
        caption: format!(
            "Images from the error result of tool call {} ({}):",
            msg.tool_call_id.as_str(),
            msg.tool_name
        ),
        images,
    })
}

fn replace_images_with_placeholder(
    content: &[ContentBlock],
    placeholder: &str,
) -> Vec<ContentBlock> {
    let mut result = Vec::with_capacity(content.len());
    let mut previous_was_placeholder = false;

    for block in content {
        match block {
            ContentBlock::Image(_) => {
                if !previous_was_placeholder {
                    result.push(ContentBlock::Text(TextContent::new(placeholder)));
                }
                previous_was_placeholder = true;
            }
            ContentBlock::Text(text) => {
                previous_was_placeholder = text.text == placeholder;
                result.push(ContentBlock::Text(text.clone()));
            }
            other => {
                previous_was_placeholder = false;
                result.push(other.clone());
            }
        }
    }

    result
}

/// Normalize a conversation for a target model before wire serialization:
/// - downgrades images when `!target.supports_images`
/// - strips cross-model thinking blocks, text signatures, and tool-call thought signatures
/// - normalizes foreign tool-call IDs via `normalize_tool_call_id` and remaps matching results
/// - drops errored/aborted assistant messages
/// - inserts synthetic `"No result provided"` error results for orphaned tool calls while keeping
///   intervening `System` messages transparent to tool-call accounting.
pub fn transform_messages<F>(
    messages: &[Message],
    target: TransformTarget<'_>,
    mut normalize_tool_call_id: Option<F>,
) -> Vec<Message>
where
    F: FnMut(&str, &AssistantMessage) -> String,
{
    let mut tool_call_id_map: HashMap<String, String> = HashMap::new();

    // Pass 1: downgrade unsupported images, strip cross-model thinking/signatures, remap tool IDs.
    let mut transformed = Vec::with_capacity(messages.len());
    for message in messages {
        match message {
            Message::System(sys) => transformed.push(Message::System(sys.clone())),
            Message::User(user) => {
                if target.supports_images {
                    transformed.push(Message::User(user.clone()));
                } else {
                    let mut downgraded = user.clone();
                    downgraded.content = replace_images_with_placeholder(
                        &user.content,
                        NON_VISION_USER_IMAGE_PLACEHOLDER,
                    );
                    transformed.push(Message::User(downgraded));
                }
            }
            Message::Custom(custom) => {
                if target.supports_images {
                    transformed.push(Message::Custom(custom.clone()));
                } else {
                    let mut downgraded = (**custom).clone();
                    let blocks = downgraded.content.into_blocks();
                    downgraded.content = pi_core::CustomMessageContent::Blocks(
                        replace_images_with_placeholder(&blocks, NON_VISION_USER_IMAGE_PLACEHOLDER),
                    );
                    transformed.push(Message::custom(downgraded));
                }
            }
            Message::ToolResult(result) => {
                let mut next = (**result).clone();
                if !target.supports_images {
                    next.content = replace_images_with_placeholder(
                        &next.content,
                        NON_VISION_TOOL_IMAGE_PLACEHOLDER,
                    );
                }
                if let Some(normalized) = tool_call_id_map.get(next.tool_call_id.as_str())
                    && normalized != next.tool_call_id.as_str()
                {
                    next.tool_call_id = ToolCallId::new(normalized.clone());
                }
                transformed.push(Message::tool_result(next));
            }
            Message::Assistant(assistant) => {
                let same_model = target.is_same_model(assistant);
                let mut content = Vec::with_capacity(assistant.content.len());
                for block in &assistant.content {
                    match block {
                        ContentBlock::Thinking(thinking) => {
                            if !same_model {
                                continue;
                            }
                            let has_signature = thinking
                                .thinking_signature
                                .as_deref()
                                .is_some_and(|sig| !sig.is_empty());
                            if thinking.redacted == Some(true)
                                || has_signature
                                || !thinking.thinking.trim().is_empty()
                            {
                                content.push(ContentBlock::Thinking(thinking.clone()));
                            }
                        }
                        ContentBlock::Text(text) => {
                            if same_model {
                                content.push(ContentBlock::Text(text.clone()));
                            } else {
                                content
                                    .push(ContentBlock::Text(TextContent::new(text.text.clone())));
                            }
                        }
                        ContentBlock::ToolCall(call) => {
                            let mut next = call.clone();
                            if !same_model {
                                next.thought_signature = None;
                                if let Some(normalize) = normalize_tool_call_id.as_mut() {
                                    let normalized = normalize(call.id.as_str(), assistant);
                                    if normalized != call.id.as_str() {
                                        tool_call_id_map.insert(
                                            call.id.as_str().to_string(),
                                            normalized.clone(),
                                        );
                                        next.id = ToolCallId::new(normalized);
                                    }
                                }
                            }
                            content.push(ContentBlock::ToolCall(next));
                        }
                        other => content.push(other.clone()),
                    }
                }
                let mut next = (**assistant).clone();
                next.content = content;
                transformed.push(Message::assistant(next));
            }
        }
    }

    // Pass 2: skip errored/aborted assistant turns and close orphaned tool calls with synthetic results.
    let mut result = Vec::with_capacity(transformed.len());
    let mut pending_tool_calls: Vec<ToolCall> = Vec::new();
    let mut existing_result_ids: HashSet<String> = HashSet::new();
    let mut held_system_messages: Vec<Message> = Vec::new();

    let close_pending = |result: &mut Vec<Message>,
                         pending: &mut Vec<ToolCall>,
                         existing: &mut HashSet<String>,
                         held: &mut Vec<Message>| {
        if !pending.is_empty() {
            for call in pending.drain(..) {
                if !existing.contains(call.id.as_str()) {
                    result.push(Message::tool_result(ToolResultMessage {
                        duration_ms: None,
                        tool_call_id: call.id,
                        tool_name: call.name,
                        content: vec![ContentBlock::Text(TextContent::new("No result provided"))],
                        details: None,
                        added_tool_names: None,
                        is_error: true,
                        usage: None,
                        timestamp_ms: now_ms(),
                    }));
                }
            }
            existing.clear();
        }
        result.append(held);
    };

    for message in transformed {
        match message {
            Message::Assistant(assistant) => {
                close_pending(
                    &mut result,
                    &mut pending_tool_calls,
                    &mut existing_result_ids,
                    &mut held_system_messages,
                );
                if matches!(
                    assistant.stop_reason,
                    StopReason::Error | StopReason::Aborted
                ) {
                    continue;
                }
                let calls = assistant.tool_calls();
                if !calls.is_empty() {
                    pending_tool_calls = calls;
                    existing_result_ids.clear();
                }
                result.push(Message::Assistant(assistant));
            }
            Message::ToolResult(tool_result) => {
                existing_result_ids.insert(tool_result.tool_call_id.as_str().to_string());
                result.push(Message::ToolResult(tool_result));
            }
            Message::System(sys) => {
                if !pending_tool_calls.is_empty() {
                    held_system_messages.push(Message::System(sys));
                } else {
                    result.push(Message::System(sys));
                }
            }
            Message::User(user) => {
                close_pending(
                    &mut result,
                    &mut pending_tool_calls,
                    &mut existing_result_ids,
                    &mut held_system_messages,
                );
                result.push(Message::User(user));
            }
            other => {
                result.push(other);
            }
        }
    }

    close_pending(
        &mut result,
        &mut pending_tool_calls,
        &mut existing_result_ids,
        &mut held_system_messages,
    );

    result
}

/// Helper to build a [`TransformTarget`] when provider/api come from strings or `ProviderId`.
pub fn target_for<'a>(
    provider: &'a ProviderId,
    api: &'a str,
    model: &'a ModelId,
    model_spec: Option<&'a ModelSpec>,
) -> TransformTarget<'a> {
    TransformTarget::from_request(provider.as_str(), api, model, model_spec)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pi_core::{SystemMessage, ThinkingContent, Usage, UserMessage, json::parse_raw_value};

    fn assistant(
        provider: &str,
        api: &str,
        model: &str,
        stop_reason: StopReason,
    ) -> AssistantMessage {
        AssistantMessage {
            duration_ms: None,
            thinking_level: None,
            provider_thinking_level: None,
            content: Vec::new(),
            api: api.to_string(),
            provider: ProviderId::new(provider),
            model: ModelId::new(model),
            response_model: None,
            response_id: None,
            diagnostics: None,
            usage: Usage::default(),
            stop_reason,
            error_message: None,
            deferred: None,
            raw_stop_reason: None,
            end_turn: None,
            timestamp_ms: 1,
        }
    }

    #[test]
    fn strips_foreign_thinking_normalizes_ids_skips_aborted_and_closes_orphans() {
        let mut foreign = assistant(
            "openai",
            "openai-responses",
            "gpt-6.2-sol",
            StopReason::ToolUse,
        );
        foreign.content = vec![
            ContentBlock::Thinking(ThinkingContent {
                thinking: "secret".to_string(),
                thinking_signature: Some("enc_123".to_string()),
                redacted: None,
            }),
            ContentBlock::ToolCall(ToolCall {
                id: ToolCallId::new("call_1|fc_very_long"),
                name: "read".to_string(),
                arguments: parse_raw_value(br#"{"path":"a.rs"}"#).expect("raw json"),
                namespace: None,
                thought_signature: Some("sig".to_string()),
            }),
        ];
        let mut aborted = assistant(
            "anthropic",
            "anthropic-messages",
            "claude-sonnet-5",
            StopReason::Aborted,
        );
        aborted.content = vec![ContentBlock::Text(TextContent::new("partial"))];

        let messages = vec![
            Message::User(UserMessage {
                content: vec![ContentBlock::Image(ImageContent {
                    data: "AAAA".to_string(),
                    mime_type: "image/png".to_string(),
                })],
                timestamp_ms: 1,
            }),
            Message::assistant(foreign),
            Message::System(SystemMessage::text("mid-convo", 2)),
            Message::assistant(aborted),
            Message::User(UserMessage::text("next", 3)),
        ];

        let target = TransformTarget {
            provider: "anthropic",
            api: "anthropic-messages",
            model: "claude-sonnet-5",
            supports_images: false,
        };
        let out = transform_messages(
            &messages,
            target,
            Some(|id: &str, _: &AssistantMessage| id.replace('|', "_")),
        );

        // User image downgraded to placeholder
        let Message::User(first_user) = &out[0] else {
            panic!("expected user");
        };
        assert_eq!(
            first_user.content,
            vec![ContentBlock::Text(TextContent::new(
                NON_VISION_USER_IMAGE_PLACEHOLDER
            ))]
        );

        // Foreign assistant thinking stripped, thought_signature cleared, tool ID normalized
        let Message::Assistant(clean) = &out[1] else {
            panic!("expected assistant");
        };
        assert_eq!(clean.content.len(), 1);
        let ContentBlock::ToolCall(call) = &clean.content[0] else {
            panic!("expected tool call");
        };
        assert_eq!(call.id.as_str(), "call_1_fc_very_long");
        assert!(call.thought_signature.is_none());

        // Orphaned tool call closed BEFORE held system message, and aborted assistant dropped
        let Message::ToolResult(synth) = &out[2] else {
            panic!("expected synthetic tool result");
        };
        assert_eq!(synth.tool_call_id.as_str(), "call_1_fc_very_long");
        assert!(synth.is_error);
        assert!(matches!(&out[3], Message::System(_)));
        assert!(matches!(&out[4], Message::User(_)));
        assert_eq!(out.len(), 5);
    }

    #[test]
    fn splits_images_from_error_tool_results_only() {
        let ok = ToolResultMessage {
            duration_ms: None,
            tool_call_id: ToolCallId::new("c1"),
            tool_name: "read".to_string(),
            content: vec![ContentBlock::Image(ImageContent {
                data: "AAAA".to_string(),
                mime_type: "image/png".to_string(),
            })],
            details: None,
            added_tool_names: None,
            is_error: false,
            usage: None,
            timestamp_ms: 1,
        };
        assert!(split_error_tool_result_images(&ok).is_none());

        let mut err = ok;
        err.is_error = true;
        err.content
            .insert(0, ContentBlock::Text(TextContent::new("boom")));
        let split = split_error_tool_result_images(&err).expect("split");
        assert_eq!(split.images.len(), 1);
        assert_eq!(split.content.len(), 2);
        assert!(split.caption.contains("c1 (read)"));
    }
}
