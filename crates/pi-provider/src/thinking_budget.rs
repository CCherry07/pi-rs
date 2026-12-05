//! Shared thinking-budget & context-window clamping helpers matching
//! `legacy/pi/packages/ai/src/api/simple-options.ts`.

use pi_core::{ContentBlock, Message, ModelSpec, ThinkingBudgets, ThinkingLevel, ToolSpec};

const CONTEXT_SAFETY_TOKENS: u64 = 4_096;
const CONTEXT_SAFETY_RATIO: f64 = 0.15;
const MIN_OUTPUT_WITH_RATIO_MARGIN: u64 = 32_768;
const MIN_MAX_TOKENS: u64 = 1;
pub const MIN_ANSWER_TOKENS: u64 = 1_024;

pub fn default_thinking_budget(level: ThinkingLevel) -> u64 {
    match level {
        ThinkingLevel::Minimal => 1_024,
        ThinkingLevel::Low => 2_048,
        ThinkingLevel::Medium => 8_192,
        ThinkingLevel::High | ThinkingLevel::XHigh | ThinkingLevel::Max => 16_384,
        ThinkingLevel::Off => 0,
    }
}

pub fn thinking_budget_for_level(
    level: ThinkingLevel,
    custom_budgets: Option<&ThinkingBudgets>,
) -> u64 {
    let clamped = match level {
        ThinkingLevel::XHigh | ThinkingLevel::Max => ThinkingLevel::High,
        other => other,
    };
    custom_budgets
        .and_then(|budgets| budgets.for_level(clamped))
        .unwrap_or_else(|| default_thinking_budget(clamped))
}

/// Cap a thinking budget so at least [`MIN_ANSWER_TOKENS`] remain under a shared output ceiling.
pub fn clamp_thinking_budget_to_answer_room(thinking_budget: u64, ceiling: u64) -> u64 {
    thinking_budget.min(ceiling.saturating_sub(MIN_ANSWER_TOKENS))
}

/// Expands `base_max_tokens` to make room for `thinking_budget` up to `model_max_tokens`,
/// matching `adjustMaxTokensForThinking` in `legacy/pi`.
pub fn adjust_max_tokens_for_thinking(
    base_max_tokens: Option<u64>,
    model_max_tokens: u64,
    level: ThinkingLevel,
    custom_budgets: Option<&ThinkingBudgets>,
) -> (u64, u64) {
    let mut thinking_budget = thinking_budget_for_level(level, custom_budgets);
    let max_tokens = match base_max_tokens {
        None => model_max_tokens,
        Some(base) => base.saturating_add(thinking_budget).min(model_max_tokens),
    };
    if max_tokens <= thinking_budget {
        thinking_budget = clamp_thinking_budget_to_answer_room(thinking_budget, max_tokens);
    }
    (max_tokens, thinking_budget)
}

/// Rough input token estimate (~4 bytes per token) matching Pi's `estimateContextTokens`.
pub fn estimate_request_input_tokens(
    system_prompt: &str,
    messages: &[Message],
    tools: &[ToolSpec],
) -> u64 {
    let mut bytes = system_prompt.len();
    for tool in tools {
        bytes = bytes
            .saturating_add(tool.name.len())
            .saturating_add(tool.description.len())
            .saturating_add(tool.parameters.get().len());
    }
    for message in messages {
        match message {
            Message::System(sys) => {
                bytes = bytes.saturating_add(sys.instruction_text().len());
                for (_, section) in &sys.sections {
                    if let Some(text) = section {
                        bytes = bytes.saturating_add(text.len());
                    }
                }
            }
            Message::User(user) => bytes = bytes.saturating_add(blocks_bytes(&user.content)),
            Message::Custom(custom) => {
                bytes = bytes.saturating_add(blocks_bytes(&custom.content.to_blocks()));
            }
            Message::Assistant(assistant) => {
                bytes = bytes.saturating_add(blocks_bytes(&assistant.content));
            }
            Message::ToolResult(result) => {
                bytes = bytes.saturating_add(blocks_bytes(&result.content));
            }
        }
    }
    (bytes as u64).div_ceil(4)
}

fn blocks_bytes(blocks: &[ContentBlock]) -> usize {
    let mut bytes = 0usize;
    for block in blocks {
        match block {
            ContentBlock::Text(text) => bytes = bytes.saturating_add(text.text.len()),
            ContentBlock::Thinking(thinking) => {
                bytes = bytes.saturating_add(thinking.thinking.len());
            }
            ContentBlock::ToolCall(call) => {
                bytes = bytes
                    .saturating_add(call.name.len())
                    .saturating_add(call.arguments.to_string().len());
            }
            ContentBlock::Image(_) => {
                // Match Pi's ~1200-token image heuristic (~4800 bytes).
                bytes = bytes.saturating_add(4_800);
            }
        }
    }
    bytes
}

/// Fit `max_tokens` inside `model.context_window` with safety margin so gateways counting slightly
/// more input tokens than estimated do not reject `input + max_tokens > contextWindow`.
pub fn clamp_max_tokens_to_context(
    model_spec: Option<&ModelSpec>,
    system_prompt: &str,
    messages: &[Message],
    tools: &[ToolSpec],
    max_tokens: u64,
) -> u64 {
    let Some(context_window) = model_spec
        .map(|spec| spec.context_window)
        .filter(|window| *window > 0)
    else {
        return max_tokens.max(MIN_MAX_TOKENS);
    };
    let input = estimate_request_input_tokens(system_prompt, messages, tools);
    let ratio_margin = ((input as f64) * CONTEXT_SAFETY_RATIO).ceil() as u64;
    let margin = CONTEXT_SAFETY_TOKENS.max(ratio_margin);
    let mut room = context_window.saturating_sub(input.saturating_add(margin));
    if room < MIN_OUTPUT_WITH_RATIO_MARGIN {
        room = MIN_OUTPUT_WITH_RATIO_MARGIN
            .min(context_window.saturating_sub(input.saturating_add(CONTEXT_SAFETY_TOKENS)));
    }
    max_tokens.min(room.max(MIN_MAX_TOKENS))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adjust_max_tokens_expands_explicit_cap_up_to_model_limit() {
        assert_eq!(
            adjust_max_tokens_for_thinking(Some(8_000), 64_000, ThinkingLevel::High, None),
            (24_384, 16_384)
        );
        assert_eq!(
            adjust_max_tokens_for_thinking(None, 64_000, ThinkingLevel::High, None),
            (64_000, 16_384)
        );
        assert_eq!(
            adjust_max_tokens_for_thinking(Some(4_096), 4_096, ThinkingLevel::High, None),
            (4_096, 3_072)
        );
    }

    #[test]
    fn clamp_max_tokens_leaves_context_safety_room() {
        let mut model = ModelSpec::new("test", "m", "M", "anthropic-messages");
        model.context_window = 32_000;
        let big_prompt = "a".repeat(80_000); // ~20,000 tokens
        let clamped = clamp_max_tokens_to_context(Some(&model), &big_prompt, &[], &[], 64_000);
        // 32_000 - 20_000 - 4_096 = 7_904
        assert_eq!(clamped, 7_904);
    }
}
