use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use garde::Validate;
use pi_core::{
    AnyModelSpec, ClassifierModelSpec, ImageModelSpec, ModelCost, ModelCostTier, ModelId,
    ModelInput, ModelInputLimits, ModelPromptCache, ModelSpec, ModelType, ProviderId,
};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::value::RawValue;
use serde_json::{Map, Value};

use crate::ModelsPluginError;

const OPENAI_COMPLETIONS_API: &str = "openai-completions";
const OPENAI_RESPONSES_API: &str = "openai-responses";
const OPENAI_CODEX_RESPONSES_API: &str = "openai-codex-responses";
const ANTHROPIC_MESSAGES_API: &str = "anthropic-messages";
const GOOGLE_GENERATIVE_AI_API: &str = "google-generative-ai";
const GOOGLE_VERTEX_API: &str = "google-vertex";
const MISTRAL_CONVERSATIONS_API: &str = "mistral-conversations";
const AZURE_OPENAI_RESPONSES_API: &str = "azure-openai-responses";
const BEDROCK_CONVERSE_STREAM_API: &str = "bedrock-converse-stream";
const PI_MESSAGES_API: &str = "pi-messages";

type ConfigSamplingParamsByThinkingLevel = BTreeMap<String, BTreeMap<String, Value>>;

#[derive(Debug, Clone)]
pub(crate) struct PreparedProvider {
    pub id: ProviderId,
    pub name: Option<String>,
    pub api: Option<String>,
    pub oauth_radius: bool,
    pub base_url: Option<String>,
    pub compat: Option<Value>,
    pub api_key: Option<String>,
    pub runtime_api_key: Option<String>,
    pub headers: BTreeMap<String, String>,
    pub auth_header: Option<bool>,
    pub models: Vec<PreparedModel>,
    pub model_overrides: BTreeMap<ModelId, PreparedOverride>,
    pub replace_models: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct PreparedModel {
    pub kind: ModelType,
    pub output: Vec<ModelInput>,
    pub id: ModelId,
    pub spec: ModelSpec,
    // Configured request headers may contain secrets or credential commands.
    // Keep them separate from metadata supplied by a registered provider.
    pub headers: BTreeMap<String, String>,
    pub catalog_headers: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct PreparedOverride {
    pub name: Option<String>,
    pub reasoning: Option<bool>,
    pub thinking_level_map: BTreeMap<String, Option<String>>,
    pub input: Option<Vec<ModelInput>>,
    pub input_limits: Option<ModelInputLimits>,
    pub prompt_cache: Option<ModelPromptCache>,
    pub sampling_params_by_thinking_level: Option<ConfigSamplingParamsByThinkingLevel>,
    pub cost: Option<PreparedCostOverride>,
    pub context_window: Option<u64>,
    pub max_tokens: Option<u64>,
    pub sampling_params: BTreeMap<String, Value>,
    pub headers: BTreeMap<String, String>,
    pub compat: Option<Value>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct PreparedCostOverride {
    pub input: Option<f64>,
    pub output: Option<f64>,
    pub cache_read: Option<f64>,
    pub cache_write: Option<f64>,
    pub image_output: Option<f64>,
    pub tiers: Option<Vec<ModelCostTier>>,
}

#[derive(Debug, Deserialize, JsonSchema, Validate)]
#[serde(deny_unknown_fields)]
#[garde(allow_unvalidated)]
struct ModelsFile {
    #[serde(default, rename = "$schema")]
    #[schemars(rename = "$schema")]
    #[allow(dead_code)]
    schema: Option<String>,
    #[garde(custom(non_blank_map_keys), dive)]
    providers: BTreeMap<String, ProviderDefinition>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema, Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
struct ProviderDefinition {
    #[garde(length(min = 1), custom(optional_non_blank))]
    name: Option<String>,
    #[garde(length(min = 1), custom(optional_non_blank))]
    base_url: Option<String>,
    #[garde(length(min = 1), custom(optional_non_blank))]
    api_key: Option<String>,
    #[garde(length(min = 1), custom(optional_non_blank))]
    api: Option<String>,
    oauth: Option<ModelsOAuthConfig>,
    #[garde(custom(optional_non_blank_map_keys))]
    headers: Option<BTreeMap<String, String>>,
    #[schemars(with = "Option<ProviderCompatSchema>")]
    #[garde(custom(optional_object_value))]
    compat: Option<Value>,
    auth_header: Option<bool>,
    #[garde(dive)]
    models: Option<Vec<ModelDefinition>>,
    #[serde(default)]
    #[garde(custom(non_blank_map_keys), dive)]
    model_overrides: BTreeMap<String, ModelOverride>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema, Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
struct ModelDefinition {
    #[serde(default, rename = "type")]
    kind: ModelTypeConfig,
    output: Option<Vec<ModelInputConfig>>,
    #[garde(length(min = 1), custom(non_blank))]
    id: String,
    #[garde(length(min = 1), custom(optional_non_blank))]
    name: Option<String>,
    #[garde(length(min = 1), custom(optional_non_blank))]
    api: Option<String>,
    #[garde(length(min = 1), custom(optional_non_blank))]
    base_url: Option<String>,
    #[serde(default)]
    reasoning: bool,
    #[serde(default)]
    #[garde(custom(validate_thinking_level_map))]
    thinking_level_map: BTreeMap<String, Option<String>>,
    input: Option<Vec<ModelInputConfig>>,
    #[schemars(with = "Option<ModelInputLimitsSchema>")]
    #[garde(custom(validate_input_limits))]
    input_limits: Option<ModelInputLimits>,
    #[schemars(with = "Option<ModelPromptCacheSchema>")]
    #[garde(custom(validate_prompt_cache))]
    prompt_cache: Option<ModelPromptCache>,
    #[garde(custom(validate_sampling_params_by_thinking_level))]
    sampling_params_by_thinking_level: Option<ConfigSamplingParamsByThinkingLevel>,
    cost: Option<ModelCostConfig>,
    #[garde(range(min = 1))]
    context_window: Option<u64>,
    #[garde(range(min = 1))]
    max_tokens: Option<u64>,
    #[serde(default)]
    sampling_params: BTreeMap<String, Value>,
    #[serde(default)]
    #[garde(custom(non_blank_map_keys))]
    headers: BTreeMap<String, String>,
    #[schemars(with = "Option<ProviderCompatSchema>")]
    #[garde(custom(optional_object_value))]
    compat: Option<Value>,
}

#[derive(Debug, Clone, Copy, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
enum ModelTypeConfig {
    #[default]
    Chat,
    Classifier,
    Image,
}

impl From<ModelTypeConfig> for ModelType {
    fn from(value: ModelTypeConfig) -> Self {
        match value {
            ModelTypeConfig::Chat => Self::Chat,
            ModelTypeConfig::Classifier => Self::Classifier,
            ModelTypeConfig::Image => Self::Image,
        }
    }
}

#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
enum ModelsOAuthConfig {
    Radius,
}

#[derive(Debug, Clone, Default, Deserialize, JsonSchema, Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
struct ModelOverride {
    #[garde(length(min = 1), custom(optional_non_blank))]
    name: Option<String>,
    reasoning: Option<bool>,
    #[serde(default)]
    #[garde(custom(validate_thinking_level_map))]
    thinking_level_map: BTreeMap<String, Option<String>>,
    input: Option<Vec<ModelInputConfig>>,
    #[schemars(with = "Option<ModelInputLimitsSchema>")]
    #[garde(custom(validate_input_limits))]
    input_limits: Option<ModelInputLimits>,
    #[schemars(with = "Option<ModelPromptCacheSchema>")]
    #[garde(custom(validate_prompt_cache))]
    prompt_cache: Option<ModelPromptCache>,
    #[garde(custom(validate_sampling_params_by_thinking_level))]
    sampling_params_by_thinking_level: Option<ConfigSamplingParamsByThinkingLevel>,
    cost: Option<ModelCostOverride>,
    #[garde(range(min = 1))]
    context_window: Option<u64>,
    #[garde(range(min = 1))]
    max_tokens: Option<u64>,
    #[serde(default)]
    sampling_params: BTreeMap<String, Value>,
    #[serde(default)]
    #[garde(custom(non_blank_map_keys))]
    headers: BTreeMap<String, String>,
    #[schemars(with = "Option<ProviderCompatSchema>")]
    #[garde(custom(optional_object_value))]
    compat: Option<Value>,
}

#[allow(dead_code)]
#[derive(JsonSchema)]
struct ModelPromptCacheSchema {
    short: Option<f64>,
    long: Option<f64>,
}

fn validate_prompt_cache(value: &Option<ModelPromptCache>, _: &()) -> garde::Result {
    if let Some(cache) = value {
        for lifetime in [cache.short, cache.long].into_iter().flatten() {
            if !lifetime.is_finite() || lifetime <= 0.0 {
                return Err(garde::Error::new(
                    "cache lifetime must be a positive number",
                ));
            }
        }
    }
    Ok(())
}

// Match Pi's open nested input-limit schemas; the core value retains the typed
// metadata, while configuration owns validation and JSON Schema publication.
#[allow(dead_code)]
#[derive(JsonSchema)]
#[serde(rename_all = "camelCase")]
struct ModelInputLimitsSchema {
    #[schemars(range(min = 1))]
    max_request_bytes: Option<u64>,
    images: Option<ModelImageInputLimitsSchema>,
}

#[allow(dead_code)]
#[derive(JsonSchema)]
#[serde(rename_all = "camelCase")]
struct ModelImageInputLimitsSchema {
    resize: Option<ModelImageResizeOptionsSchema>,
    #[schemars(range(min = 1))]
    max_per_message: Option<usize>,
    #[schemars(range(min = 1))]
    max_per_request: Option<usize>,
}

#[allow(dead_code)]
#[derive(JsonSchema)]
#[serde(rename_all = "camelCase")]
struct ModelImageResizeOptionsSchema {
    #[schemars(range(min = 1))]
    max_width: Option<u32>,
    #[schemars(range(min = 1))]
    max_height: Option<u32>,
    #[schemars(range(min = 1))]
    max_bytes: Option<usize>,
    #[schemars(range(min = 1, max = 100))]
    jpeg_quality: Option<u8>,
}

fn validate_input_limits(value: &Option<ModelInputLimits>, _context: &()) -> garde::Result {
    let Some(limits) = value else { return Ok(()) };
    let images = limits.images.unwrap_or_default();
    let resize = images.resize.unwrap_or_default();
    if limits.max_request_bytes == Some(0)
        || images.max_per_message == Some(0)
        || images.max_per_request == Some(0)
        || resize.max_width == Some(0)
        || resize.max_height == Some(0)
        || resize.max_bytes == Some(0)
        || resize
            .jpeg_quality
            .is_some_and(|quality| !(1..=100).contains(&quality))
    {
        return Err(garde::Error::new(
            "input limits must be positive; JPEG quality must be 1..=100",
        ));
    }
    Ok(())
}

fn merge_input_limits(
    base: Option<ModelInputLimits>,
    overrides: Option<ModelInputLimits>,
) -> Option<ModelInputLimits> {
    let Some(overrides) = overrides else {
        return base;
    };
    let mut base = base.unwrap_or_default();
    macro_rules! overlay {
        ($base:ident, $overrides:ident, $($field:ident),+) => {
            $( $base.$field = $overrides.$field.or($base.$field); )+
        };
    }
    overlay!(base, overrides, max_request_bytes);
    if let Some(images) = overrides.images {
        let mut merged = base.images.unwrap_or_default();
        overlay!(merged, images, max_per_message, max_per_request);
        if let Some(resize) = images.resize {
            let mut profile = merged.resize.unwrap_or_default();
            overlay!(
                profile,
                resize,
                max_width,
                max_height,
                max_bytes,
                jpeg_quality
            );
            merged.resize = Some(profile);
        }
        base.images = Some(merged);
    }
    Some(base)
}

#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ModelCostOverride {
    input: Option<f64>,
    output: Option<f64>,
    cache_read: Option<f64>,
    cache_write: Option<f64>,
    image_output: Option<f64>,
    tiers: Option<Vec<ModelCostTierConfig>>,
}

#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
enum ModelInputConfig {
    Text,
    Image,
}

impl From<ModelInputConfig> for ModelInput {
    fn from(value: ModelInputConfig) -> Self {
        match value {
            ModelInputConfig::Text => Self::Text,
            ModelInputConfig::Image => Self::Image,
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ModelCostConfig {
    input: f64,
    output: f64,
    cache_read: f64,
    cache_write: f64,
    #[serde(default)]
    image_output: Option<f64>,
    #[serde(default)]
    tiers: Vec<ModelCostTierConfig>,
}

impl From<ModelCostConfig> for ModelCost {
    fn from(value: ModelCostConfig) -> Self {
        Self {
            input: value.input,
            output: value.output,
            cache_read: value.cache_read,
            cache_write: value.cache_write,
            image_output: value.image_output,
            tiers: value.tiers.into_iter().map(Into::into).collect(),
        }
    }
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ModelCostTierConfig {
    input_tokens_above: u64,
    input: f64,
    output: f64,
    cache_read: f64,
    cache_write: f64,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(untagged)]
enum ProviderCompatSchema {
    OpenAiCompletions(Box<OpenAiCompletionsCompatSchema>),
    OpenAiResponses(OpenAiResponsesCompatSchema),
    AnthropicMessages(AnthropicMessagesCompatSchema),
    Bedrock(BedrockCompatSchema),
    MistralConversations(MistralConversationsCompatSchema),
    Google(GoogleCompatSchema),
    SystemOne(SystemOneCompatSchema),
}

#[allow(dead_code)]
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
struct BedrockCompatSchema {
    supports_strict_mode: Option<bool>,
    supports_reasoning_replay: Option<bool>,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
struct MistralConversationsCompatSchema {
    supports_mid_convo_system_messages: Option<bool>,
    supports_strict_mode: Option<bool>,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
struct GoogleCompatSchema {
    supports_strict_mode: Option<bool>,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
struct SystemOneCompatSchema {
    image_input: Option<SystemOneImageInput>,
    send_image_opt_in_header: Option<bool>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
enum SystemOneImageInput {
    Assets,
    Images,
    StateImageUrls,
}

// Pi's TypeBox compat objects intentionally leave additional properties open.
// Keep known fields typed while preserving provider-specific and forward-compatible
// top-level keys for the concrete provider implementation.
#[allow(dead_code)]
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
struct OpenAiCompletionsCompatSchema {
    supports_store: Option<bool>,
    supports_developer_role: Option<bool>,
    supports_reasoning_effort: Option<bool>,
    supports_usage_in_streaming: Option<bool>,
    supports_finish_reason: Option<bool>,
    max_tokens_field: Option<MaxTokensFieldSchema>,
    requires_tool_result_name: Option<bool>,
    requires_assistant_after_tool_result: Option<bool>,
    requires_non_null_assistant_content: Option<bool>,
    requires_tools_with_tool_history: Option<bool>,
    requires_thinking_as_text: Option<bool>,
    requires_reasoning_content_on_assistant_messages: Option<bool>,
    thinking_format: Option<ThinkingFormatSchema>,
    chat_template_kwargs: Option<BTreeMap<String, ChatTemplateKwargSchema>>,
    chat_template_args: Option<BTreeMap<String, ChatTemplateKwargSchema>>,
    cache_control_format: Option<CacheControlFormatSchema>,
    open_router_routing: Option<OpenRouterRoutingSchema>,
    vercel_gateway_routing: Option<VercelGatewayRoutingSchema>,
    zai_tool_stream: Option<bool>,
    supports_thinking_token_budget: Option<bool>,
    thinking_token_budget_field: Option<ThinkingTokenBudgetFieldSchema>,
    #[serde(rename = "supportsOpenAIGrammarTools")]
    #[schemars(rename = "supportsOpenAIGrammarTools")]
    supports_open_ai_grammar_tools: Option<bool>,
    supports_mid_convo_system_messages: Option<bool>,
    supports_mid_convo_tool_additions: Option<bool>,
    supports_strict_mode: Option<bool>,
    send_session_affinity_headers: Option<bool>,
    deferred_tools_mode: Option<DeferredToolsModeSchema>,
    session_affinity_format: Option<SessionAffinityFormatSchema>,
    prompt_cache_key_mode: Option<PromptCacheKeyModeSchema>,
    supports_long_cache_retention: Option<bool>,
    vllm_priority: Option<f64>,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
struct OpenAiResponsesCompatSchema {
    supports_developer_role: Option<bool>,
    session_affinity_format: Option<SessionAffinityFormatSchema>,
    supports_long_cache_retention: Option<bool>,
    supports_strict_mode: Option<bool>,
    #[serde(rename = "supportsOpenAIGrammarTools")]
    #[schemars(rename = "supportsOpenAIGrammarTools")]
    supports_open_ai_grammar_tools: Option<bool>,
    supports_additional_tools: Option<bool>,
    supports_tool_search: Option<bool>,
    supports_explicit_prompt_cache_mode: Option<bool>,
    supports_mid_convo_effort: Option<bool>,
    supports_mid_convo_system_messages: Option<bool>,
    supports_max_output_tokens: Option<bool>,
    prompt_cache_key_mode: Option<PromptCacheKeyModeSchema>,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
struct AnthropicMessagesCompatSchema {
    supports_eager_tool_input_streaming: Option<bool>,
    supports_long_cache_retention: Option<bool>,
    send_session_affinity_headers: Option<bool>,
    session_affinity_format: Option<AnthropicSessionAffinityFormatSchema>,
    send_session_metadata_user_id: Option<bool>,
    supports_cache_control_on_tools: Option<bool>,
    supports_temperature: Option<bool>,
    force_adaptive_thinking: Option<bool>,
    allow_empty_signature: Option<bool>,
    supports_strict_tools: Option<bool>,
    supports_mid_convo_effort: Option<bool>,
    supports_mid_convo_system_messages: Option<bool>,
    supports_mid_convo_tool_changes: Option<bool>,
    supports_message_threads: Option<bool>,
    allowed_fallback_models: Option<Vec<AnthropicFallbackModelSchema>>,
    supports_tool_references: Option<bool>,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
enum AnthropicSessionAffinityFormatSchema {
    Anthropic,
    Openrouter,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(untagged)]
enum AnthropicFallbackModelSchema {
    Legacy(String),
    Model {
        provider: String,
        model: String,
        cost: ModelCostConfig,
    },
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum MaxTokensFieldSchema {
    MaxCompletionTokens,
    MaxTokens,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
enum ThinkingFormatSchema {
    Openai,
    Openrouter,
    Together,
    Baseten,
    Deepseek,
    Zai,
    Qwen,
    ChatTemplate,
    QwenChatTemplate,
    StringThinking,
    AntLing,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
enum PromptCacheKeyModeSchema {
    Auto,
    Enabled,
    Disabled,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
enum CacheControlFormatSchema {
    Anthropic,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
enum DeferredToolsModeSchema {
    Kimi,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
enum SessionAffinityFormatSchema {
    Openai,
    OpenaiNosession,
    Openrouter,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize, JsonSchema)]
enum ThinkingTokenBudgetFieldSchema {
    #[serde(rename = "thinking_token_budget")]
    #[schemars(rename = "thinking_token_budget")]
    TokenBudget,
    #[serde(rename = "thinking_budget")]
    #[schemars(rename = "thinking_budget")]
    Budget,
    #[serde(rename = "thinking_budget_tokens")]
    #[schemars(rename = "thinking_budget_tokens")]
    BudgetTokens,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(untagged)]
enum ChatTemplateKwargSchema {
    String(String),
    Number(f64),
    Boolean(bool),
    Null(()),
    Variable(ChatTemplateVariableSchema),
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ChatTemplateVariableSchema {
    #[serde(rename = "$var")]
    #[schemars(rename = "$var")]
    variable: ChatTemplateVariableNameSchema,
    omit_when_off: Option<bool>,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize, JsonSchema)]
enum ChatTemplateVariableNameSchema {
    #[serde(rename = "thinking.enabled")]
    #[schemars(rename = "thinking.enabled")]
    Enabled,
    #[serde(rename = "thinking.effort")]
    #[schemars(rename = "thinking.effort")]
    Effort,
    #[serde(rename = "thinking.budget")]
    #[schemars(rename = "thinking.budget")]
    Budget,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct VercelGatewayRoutingSchema {
    only: Option<Vec<String>>,
    order: Option<Vec<String>>,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct OpenRouterRoutingSchema {
    allow_fallbacks: Option<bool>,
    require_parameters: Option<bool>,
    data_collection: Option<DataCollectionSchema>,
    zdr: Option<bool>,
    enforce_distillable_text: Option<bool>,
    order: Option<Vec<String>>,
    only: Option<Vec<String>>,
    ignore: Option<Vec<String>>,
    quantizations: Option<Vec<String>>,
    sort: Option<OpenRouterSortSchema>,
    max_price: Option<OpenRouterMaxPriceSchema>,
    preferred_min_throughput: Option<NumberOrPercentilesSchema>,
    preferred_max_latency: Option<NumberOrPercentilesSchema>,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
enum DataCollectionSchema {
    Deny,
    Allow,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(untagged)]
enum OpenRouterSortSchema {
    String(String),
    Object(OpenRouterSortObjectSchema),
}

#[allow(dead_code)]
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct OpenRouterSortObjectSchema {
    by: Option<String>,
    partition: Option<String>,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct OpenRouterMaxPriceSchema {
    prompt: Option<NumberOrStringSchema>,
    completion: Option<NumberOrStringSchema>,
    image: Option<NumberOrStringSchema>,
    audio: Option<NumberOrStringSchema>,
    request: Option<NumberOrStringSchema>,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(untagged)]
enum NumberOrStringSchema {
    Number(f64),
    String(String),
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(untagged)]
enum NumberOrPercentilesSchema {
    Number(f64),
    Percentiles(PercentileCutoffsSchema),
}

#[allow(dead_code)]
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct PercentileCutoffsSchema {
    p50: Option<f64>,
    p75: Option<f64>,
    p90: Option<f64>,
    p99: Option<f64>,
}

impl From<ModelCostTierConfig> for ModelCostTier {
    fn from(value: ModelCostTierConfig) -> Self {
        Self {
            input_tokens_above: value.input_tokens_above,
            input: value.input,
            output: value.output,
            cache_read: value.cache_read,
            cache_write: value.cache_write,
        }
    }
}

impl From<ModelCostOverride> for PreparedCostOverride {
    fn from(value: ModelCostOverride) -> Self {
        Self {
            input: value.input,
            output: value.output,
            cache_read: value.cache_read,
            cache_write: value.cache_write,
            image_output: value.image_output,
            tiers: value
                .tiers
                .map(|tiers| tiers.into_iter().map(Into::into).collect()),
        }
    }
}

impl From<ModelOverride> for PreparedOverride {
    fn from(value: ModelOverride) -> Self {
        Self {
            name: value.name,
            reasoning: value.reasoning,
            thinking_level_map: value.thinking_level_map,
            input: value
                .input
                .map(|input| input.into_iter().map(Into::into).collect()),
            input_limits: value.input_limits,
            prompt_cache: value.prompt_cache,
            sampling_params_by_thinking_level: value.sampling_params_by_thinking_level,
            cost: value.cost.map(Into::into),
            context_window: value.context_window,
            max_tokens: value.max_tokens,
            sampling_params: value.sampling_params,
            headers: value.headers,
            compat: value.compat,
        }
    }
}

pub(crate) fn models_json_schema() -> Value {
    serde_json::to_value(schemars::schema_for!(ModelsFile))
        .expect("a generated models.json schema must serialize")
}

pub(crate) fn load_models_file(
    path: &Path,
    runtime_api_keys: &BTreeMap<ProviderId, String>,
) -> Result<Vec<PreparedProvider>, ModelsPluginError> {
    let content = match std::fs::read_to_string(path) {
        Ok(content) => content,
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(source) => {
            return Err(ModelsPluginError::Read {
                path: path.to_path_buf(),
                source,
            });
        }
    };
    let label = path.display().to_string();
    compile_models_document(&label, &content, runtime_api_keys)
}

pub(crate) fn compile_models_document(
    source_label: &str,
    content: &str,
    runtime_api_keys: &BTreeMap<ProviderId, String>,
) -> Result<Vec<PreparedProvider>, ModelsPluginError> {
    let content = content.strip_prefix('\u{feff}').unwrap_or(content);
    let stripped = strip_json_comments(content).map_err(|message| ModelsPluginError::Parse {
        source_label: source_label.to_string(),
        message,
    })?;
    let parsed: ModelsFile =
        serde_json::from_str(&stripped).map_err(|error| ModelsPluginError::Parse {
            source_label: source_label.to_string(),
            message: error.to_string(),
        })?;

    parsed
        .compile(runtime_api_keys)
        .map_err(|message| ModelsPluginError::Invalid {
            source_label: source_label.to_string(),
            message,
        })
}

pub(crate) fn compile_extension_provider(
    id: &ProviderId,
    config: Value,
    runtime_api_keys: &BTreeMap<ProviderId, String>,
) -> Result<PreparedProvider, ModelsPluginError> {
    let definition = serde_json::from_value::<ProviderDefinition>(config).map_err(|error| {
        ModelsPluginError::InvalidExtension {
            provider: id.clone(),
            message: error.to_string(),
        }
    })?;
    definition
        .validate()
        .map_err(|report| ModelsPluginError::InvalidExtension {
            provider: id.clone(),
            message: report.to_string(),
        })?;
    definition
        .compile(
            id.to_string(),
            runtime_api_keys,
            ProviderModelComposition::Replace,
        )
        .map_err(|message| ModelsPluginError::InvalidExtension {
            provider: id.clone(),
            message,
        })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProviderModelComposition {
    Upsert,
    Replace,
}

impl PreparedProvider {
    #[cfg(test)]
    fn compose_with_base(&self, base_models: &[ModelSpec]) -> Result<Self, String> {
        let base = base_models
            .iter()
            .cloned()
            .map(AnyModelSpec::Chat)
            .map(PreparedModel::from_catalog)
            .collect::<Vec<_>>();
        self.compose_prepared(&base, true)
    }

    pub(crate) fn overlay_on(&self, lower: &Self) -> Self {
        let mut overlay = self.clone();
        if overlay.name.is_none() {
            overlay.name.clone_from(&lower.name);
        }
        if overlay.api.is_none() {
            overlay.api.clone_from(&lower.api);
        }
        if overlay.base_url.is_none() {
            overlay.base_url.clone_from(&lower.base_url);
        }
        overlay.compat = merge_compat(lower.compat.clone(), overlay.compat.take());
        if overlay.api_key.is_none() {
            overlay.api_key.clone_from(&lower.api_key);
        }
        if overlay.runtime_api_key.is_none() {
            overlay.runtime_api_key.clone_from(&lower.runtime_api_key);
        }
        let mut headers = lower.headers.clone();
        headers.extend(std::mem::take(&mut overlay.headers));
        overlay.headers = headers;
        if overlay.auth_header.is_none() {
            overlay.auth_header = lower.auth_header;
        }
        overlay.oauth_radius = overlay.oauth_radius || lower.oauth_radius;
        overlay
    }

    pub(crate) fn apply_model_overrides(&self, models: &mut [PreparedModel]) -> Result<(), String> {
        for model in &mut *models {
            if model.kind != ModelType::Chat {
                continue;
            }
            let Some(model_override) = self.model_overrides.get(&model.id) else {
                continue;
            };
            apply_override(&mut model.spec, model_override);
            let mut headers = model_override.headers.clone();
            // Pi gives the concrete custom model definition precedence over
            // modelOverrides for request headers.
            headers.extend(std::mem::take(&mut model.headers));
            model.headers = headers;
        }
        for model in models {
            validate_model(model)?;
            validate_compat(&self.id, &model.spec)?;
        }
        Ok(())
    }

    pub(crate) fn compose_prepared(
        &self,
        base_models: &[PreparedModel],
        apply_model_overrides: bool,
    ) -> Result<Self, String> {
        self.compose_prepared_with_compat(base_models, apply_model_overrides, self.compat.as_ref())
    }

    pub(crate) fn compose_prepared_with_compat(
        &self,
        base_models: &[PreparedModel],
        apply_model_overrides: bool,
        base_overlay_compat: Option<&Value>,
    ) -> Result<Self, String> {
        let defaults = base_models
            .iter()
            .cloned()
            .map(|mut model| {
                if !self.oauth_radius
                    && let Some(base_url) = &self.base_url
                {
                    model.spec.base_url = Some(base_url.clone());
                }
                if let Some(compat) = base_overlay_compat {
                    model.spec.compat =
                        merge_model_compat(model.spec.compat.take(), Some(compat.clone()));
                }
                model
            })
            .collect::<Vec<_>>();
        let mut models = if self.replace_models {
            Vec::new()
        } else {
            defaults.clone()
        };

        for configured in &self.models {
            let existing_index = models
                .iter()
                .position(|model| model.kind == configured.kind && model.id == configured.id);
            let preferred_api = (!configured.spec.api.is_empty())
                .then_some(configured.spec.api.as_str())
                .or(if configured.kind == ModelType::Chat {
                    self.api.as_deref()
                } else {
                    None
                });
            let exact_default = defaults
                .iter()
                .find(|model| model.kind == configured.kind && model.id == configured.id);
            let default = exact_default
                .or_else(|| {
                    preferred_api.and_then(|api| {
                        defaults
                            .iter()
                            .find(|model| model.kind == configured.kind && model.spec.api == api)
                    })
                })
                .or_else(|| {
                    (configured.kind == ModelType::Chat).then(|| {
                        defaults.iter().find(|model| {
                            model.kind == ModelType::Chat
                                && model.spec.api == OPENAI_COMPLETIONS_API
                        })
                    })?
                })
                .or_else(|| defaults.iter().find(|model| model.kind == configured.kind));
            let mut model = configured.clone();
            if model.spec.api.is_empty() {
                model.spec.api = (if model.kind == ModelType::Chat {
                    self.api.clone()
                } else {
                    None
                })
                .or_else(|| default.map(|model| model.spec.api.clone()))
                .ok_or_else(|| {
                    format!(
                        "provider {}, model {}: no api specified at model or provider level",
                        self.id, model.id
                    )
                })?;
            }
            if model.spec.base_url.is_none() {
                model.spec.base_url = self
                    .base_url
                    .clone()
                    .or_else(|| default.and_then(|model| model.spec.base_url.clone()));
            }
            if model.spec.base_url.is_none() {
                return Err(format!(
                    "provider {}, model {}: baseUrl is required for a custom model",
                    self.id, model.id
                ));
            }
            // Only inherit headers when overriding the same model id, never from an unrelated model.
            if let Some(exact) = exact_default
                && !exact.headers.is_empty()
            {
                let mut headers = exact.headers.clone();
                headers.extend(std::mem::take(&mut model.headers));
                model.headers = headers;
            }
            match existing_index {
                Some(index) => models[index] = model,
                None => models.push(model),
            }
        }

        if apply_model_overrides {
            self.apply_model_overrides(&mut models)?;
        }
        for model in &models {
            validate_model(model)?;
            validate_compat(&self.id, &model.spec)?;
        }

        let mut composed = self.clone();
        composed.models = models;
        Ok(composed)
    }
}

fn validate_compat(provider: &ProviderId, model: &ModelSpec) -> Result<(), String> {
    let Some(compat) = &model.compat else {
        return Ok(());
    };
    let result = match model.api.as_str() {
        OPENAI_COMPLETIONS_API => {
            serde_json::from_str::<OpenAiCompletionsCompatSchema>(compat.get()).map(|_| ())
        }
        OPENAI_RESPONSES_API | AZURE_OPENAI_RESPONSES_API | OPENAI_CODEX_RESPONSES_API => {
            serde_json::from_str::<OpenAiResponsesCompatSchema>(compat.get()).map(|_| ())
        }
        ANTHROPIC_MESSAGES_API => {
            serde_json::from_str::<AnthropicMessagesCompatSchema>(compat.get()).map(|_| ())
        }
        BEDROCK_CONVERSE_STREAM_API => {
            serde_json::from_str::<BedrockCompatSchema>(compat.get()).map(|_| ())
        }
        MISTRAL_CONVERSATIONS_API => {
            serde_json::from_str::<MistralConversationsCompatSchema>(compat.get()).map(|_| ())
        }
        GOOGLE_GENERATIVE_AI_API | GOOGLE_VERTEX_API => {
            serde_json::from_str::<GoogleCompatSchema>(compat.get()).map(|_| ())
        }
        "typesafe-system-one" | "cloudflare-workers-ai-system-one" => {
            serde_json::from_str::<SystemOneCompatSchema>(compat.get()).map(|_| ())
        }
        _ => Ok(()),
    };
    result.map_err(|error| {
        format!(
            "provider {provider}, model {}: invalid compat for API {:?}: {error}",
            model.id, model.api
        )
    })
}

impl ModelsFile {
    fn compile(
        self,
        runtime_api_keys: &BTreeMap<ProviderId, String>,
    ) -> Result<Vec<PreparedProvider>, String> {
        self.validate().map_err(|report| report.to_string())?;
        self.providers
            .into_iter()
            .map(|(id, provider)| {
                provider.compile(id, runtime_api_keys, ProviderModelComposition::Upsert)
            })
            .collect()
    }
}

impl ProviderDefinition {
    fn compile(
        self,
        id: String,
        runtime_api_keys: &BTreeMap<ProviderId, String>,
        composition: ProviderModelComposition,
    ) -> Result<PreparedProvider, String> {
        let provider = self;
        let oauth_radius = provider.oauth.is_some();
        if oauth_radius && provider.base_url.is_none() {
            return Err(format!(
                "provider {id}: \"baseUrl\" is required when \"oauth\" is set"
            ));
        }
        let has_models_field = provider.models.is_some();
        let has_non_empty_models = provider
            .models
            .as_ref()
            .is_some_and(|models| !models.is_empty());
        if composition == ProviderModelComposition::Upsert
            && !has_non_empty_models
            && !oauth_radius
            && provider.base_url.is_none()
            && provider.api_key.is_none()
            && provider.api.is_none()
            && provider.headers.is_none()
            && provider.compat.is_none()
            && provider.model_overrides.is_empty()
            && provider.auth_header.is_none()
        {
            return Err(format!(
                "provider {id}: must configure baseUrl, apiKey, api, headers, modelOverrides, or models"
            ));
        }

        let provider_api = match provider.api.as_deref() {
            Some(api) => Some(normalize_api(&id, None, api)?),
            None if oauth_radius => Some(PI_MESSAGES_API.to_string()),
            None => None,
        };
        let provider_compat = provider.compat.clone();
        let definitions = provider.models.unwrap_or_default();
        let mut seen = HashSet::new();
        let mut models = Vec::with_capacity(definitions.len());
        for definition in definitions {
            if !seen.insert((ModelType::from(definition.kind), definition.id.clone())) {
                return Err(format!(
                    "provider {id}: duplicate model id {:?}",
                    definition.id
                ));
            }
            models.push(definition.compile(
                &id,
                provider_api.as_deref(),
                provider.base_url.as_deref(),
                provider_compat.as_ref(),
            )?);
        }

        let model_overrides = provider
            .model_overrides
            .into_iter()
            .map(|(model_id, value)| (ModelId::new(model_id), value.into()))
            .collect();

        let provider_id = ProviderId::new(id);
        Ok(PreparedProvider {
            runtime_api_key: runtime_api_keys.get(&provider_id).cloned(),
            id: provider_id,
            name: provider.name,
            api: provider_api,
            oauth_radius,
            base_url: provider.base_url,
            compat: provider_compat,
            api_key: provider.api_key,
            headers: provider.headers.unwrap_or_default(),
            auth_header: provider.auth_header,
            models,
            model_overrides,
            replace_models: composition == ProviderModelComposition::Replace && has_models_field,
        })
    }
}

impl ModelDefinition {
    fn compile(
        self,
        provider: &str,
        provider_api: Option<&str>,
        provider_base_url: Option<&str>,
        provider_compat: Option<&Value>,
    ) -> Result<PreparedModel, String> {
        let definition = self;
        let api = match definition.api.as_deref().or(provider_api) {
            Some(api) => normalize_api(provider, Some(&definition.id), api)?,
            // A custom model under a built-in provider inherits the API from
            // the replaced model (or the provider's first model) during
            // generation registration, when that catalog is available.
            None => String::new(),
        };
        let base_url = definition
            .base_url
            .clone()
            .or_else(|| provider_base_url.map(str::to_string));
        let context_window = definition.context_window.unwrap_or(128_000);
        let max_tokens = definition.max_tokens.unwrap_or(16_384);

        let mut spec = ModelSpec::new(
            provider,
            definition.id.as_str(),
            definition
                .name
                .clone()
                .unwrap_or_else(|| definition.id.clone()),
            api,
        );
        spec.base_url = base_url;
        spec.reasoning = definition.reasoning;
        spec.thinking_level_map = definition.thinking_level_map;
        spec.input = definition.input.map_or_else(
            || vec![ModelInput::Text],
            |input| input.into_iter().map(Into::into).collect(),
        );
        spec.input_limits = definition.input_limits;
        spec.prompt_cache = definition.prompt_cache.map(Box::new);
        spec.sampling_params_by_thinking_level = definition
            .sampling_params_by_thinking_level
            .map(raw_sampling_levels);
        spec.cost = definition.cost.map(Into::into).unwrap_or_default();
        spec.context_window = context_window;
        spec.max_tokens = max_tokens;
        spec.sampling_params = raw_map(definition.sampling_params);
        spec.compat = merge_compat(provider_compat.cloned(), definition.compat).map(raw_value);

        let headers = definition.headers;
        Ok(PreparedModel {
            catalog_headers: BTreeMap::new(),
            kind: definition.kind.into(),
            output: definition
                .output
                .map(|items| items.into_iter().map(Into::into).collect())
                .unwrap_or_else(|| vec![ModelInput::Image]),
            id: spec.id.clone(),
            spec,
            headers,
        })
    }
}

pub(crate) fn apply_override(spec: &mut ModelSpec, value: &PreparedOverride) {
    if let Some(name) = &value.name {
        spec.name.clone_from(name);
    }
    if let Some(reasoning) = value.reasoning {
        spec.reasoning = reasoning;
    }
    spec.thinking_level_map
        .extend(value.thinking_level_map.clone());
    if let Some(input) = &value.input {
        spec.input.clone_from(input);
    }
    spec.input_limits = merge_input_limits(spec.input_limits, value.input_limits);
    if let Some(cache) = value.prompt_cache {
        let base = spec.prompt_cache.get_or_insert_with(Box::default);
        base.short = cache.short.or(base.short);
        base.long = cache.long.or(base.long);
    }
    if let Some(levels) = &value.sampling_params_by_thinking_level {
        let base = spec
            .sampling_params_by_thinking_level
            .get_or_insert_with(BTreeMap::new);
        // Pi merges each known thinking level's fields, not the whole level object.
        for level in pi_core::ThinkingLevel::ALL {
            if let Some(params) = levels.get(level.as_str()) {
                base.entry(level.as_str().to_string())
                    .or_default()
                    .extend(raw_map(params.clone()));
            }
        }
    }
    if let Some(cost) = &value.cost {
        if let Some(input) = cost.input {
            spec.cost.input = input;
        }
        if let Some(output) = cost.output {
            spec.cost.output = output;
        }
        if let Some(cache_read) = cost.cache_read {
            spec.cost.cache_read = cache_read;
        }
        if let Some(cache_write) = cost.cache_write {
            spec.cost.cache_write = cache_write;
        }
        if let Some(image_output) = cost.image_output {
            spec.cost.image_output = Some(image_output);
        }
        if let Some(tiers) = &cost.tiers {
            spec.cost.tiers.clone_from(tiers);
        }
    }
    if let Some(context_window) = value.context_window {
        spec.context_window = context_window;
    }
    if let Some(max_tokens) = value.max_tokens {
        spec.max_tokens = max_tokens;
    }
    spec.sampling_params
        .extend(raw_map(value.sampling_params.clone()));
    spec.compat = merge_model_compat(spec.compat.take(), value.compat.clone());
}

fn normalize_api(provider: &str, model: Option<&str>, api: &str) -> Result<String, String> {
    let canonical = match api {
        "openai-completions" | "openai-chat-completions" | "openai-compatible" => {
            OPENAI_COMPLETIONS_API
        }
        OPENAI_RESPONSES_API => OPENAI_RESPONSES_API,
        OPENAI_CODEX_RESPONSES_API => OPENAI_CODEX_RESPONSES_API,
        ANTHROPIC_MESSAGES_API => ANTHROPIC_MESSAGES_API,
        GOOGLE_GENERATIVE_AI_API => GOOGLE_GENERATIVE_AI_API,
        GOOGLE_VERTEX_API => GOOGLE_VERTEX_API,
        MISTRAL_CONVERSATIONS_API => MISTRAL_CONVERSATIONS_API,
        AZURE_OPENAI_RESPONSES_API => AZURE_OPENAI_RESPONSES_API,
        BEDROCK_CONVERSE_STREAM_API => BEDROCK_CONVERSE_STREAM_API,
        PI_MESSAGES_API => PI_MESSAGES_API,
        "typesafe-system-one"
        | "cloudflare-workers-ai-system-one"
        | "openai-decisions"
        | "llama-cpp-classify"
        | "pi-decision"
        | "openrouter-images"
        | "openrouter-chat-images"
        | "pi-image" => api,
        other => {
            let target = model.map_or_else(
                || format!("provider {provider}"),
                |model| format!("provider {provider}, model {model}"),
            );
            return Err(format!(
                "{target}: unsupported api {other:?}; this build supports openai-completions, openai-responses, azure-openai-responses, mistral-conversations, anthropic-messages, google-generative-ai, google-vertex, bedrock-converse-stream, and pi-messages"
            ));
        }
    };
    Ok(canonical.to_string())
}

fn non_blank(value: &str, _: &()) -> garde::Result {
    if value.trim().is_empty() {
        Err(garde::Error::new("must contain a non-whitespace character"))
    } else {
        Ok(())
    }
}

fn optional_non_blank(value: &Option<String>, context: &()) -> garde::Result {
    value
        .as_deref()
        .map_or(Ok(()), |value| non_blank(value, context))
}

fn non_blank_map_keys<V>(values: &BTreeMap<String, V>, _: &()) -> garde::Result {
    if let Some(key) = values.keys().find(|key| key.trim().is_empty()) {
        return Err(garde::Error::new(format!(
            "map key {key:?} must contain a non-whitespace character"
        )));
    }
    Ok(())
}

fn optional_non_blank_map_keys<V>(
    values: &Option<BTreeMap<String, V>>,
    context: &(),
) -> garde::Result {
    values
        .as_ref()
        .map_or(Ok(()), |values| non_blank_map_keys(values, context))
}

fn validate_thinking_level_map(map: &BTreeMap<String, Option<String>>, _: &()) -> garde::Result {
    const LEVELS: [&str; 7] = ["off", "minimal", "low", "medium", "high", "xhigh", "max"];
    if let Some(level) = map.keys().find(|level| !LEVELS.contains(&level.as_str())) {
        return Err(garde::Error::new(format!(
            "unknown thinking level {level:?}"
        )));
    }
    Ok(())
}

fn validate_sampling_params_by_thinking_level(
    map: &Option<ConfigSamplingParamsByThinkingLevel>,
    _: &(),
) -> garde::Result {
    const LEVELS: [&str; 7] = ["off", "minimal", "low", "medium", "high", "xhigh", "max"];
    if let Some(levels) = map
        && let Some(level) = levels
            .keys()
            .find(|level| !LEVELS.contains(&level.as_str()))
    {
        return Err(garde::Error::new(format!(
            "unknown thinking level {level:?}"
        )));
    }
    Ok(())
}

fn optional_object_value(value: &Option<Value>, _: &()) -> garde::Result {
    match value {
        Some(value) if !value.is_object() => Err(garde::Error::new("must be an object")),
        _ => Ok(()),
    }
}

fn merge_compat(base: Option<Value>, overlay: Option<Value>) -> Option<Value> {
    match (base, overlay) {
        (None, None) => None,
        (Some(value), None) | (None, Some(value)) => Some(value),
        (Some(Value::Object(mut base)), Some(Value::Object(overlay))) => {
            merge_compat_objects(&mut base, overlay);
            Some(Value::Object(base))
        }
        (_, overlay) => overlay,
    }
}

fn merge_model_compat(
    base: Option<Arc<RawValue>>,
    overlay: Option<Value>,
) -> Option<Arc<RawValue>> {
    merge_compat(base.map(|value| raw_to_value(&value)), overlay).map(raw_value)
}

fn raw_sampling_levels(
    levels: ConfigSamplingParamsByThinkingLevel,
) -> pi_core::ModelSamplingParamsByThinkingLevel {
    levels
        .into_iter()
        .map(|(level, values)| (level, raw_map(values)))
        .collect()
}

fn raw_map(values: BTreeMap<String, Value>) -> BTreeMap<String, Arc<RawValue>> {
    values
        .into_iter()
        .map(|(name, value)| (name, raw_value(value)))
        .collect()
}

fn raw_value(value: Value) -> Arc<RawValue> {
    pi_core::json::parse_raw_value(
        &serde_json::to_vec(&value).expect("configuration JSON always serializes"),
    )
    .expect("serialized configuration JSON is valid")
}

fn raw_to_value(value: &RawValue) -> Value {
    serde_json::from_str(value.get()).expect("raw configuration contains valid JSON")
}

fn merge_compat_objects(base: &mut Map<String, Value>, overlay: Map<String, Value>) {
    for (key, value) in overlay {
        const NESTED_MERGE_KEYS: [&str; 4] = [
            "openRouterRouting",
            "vercelGatewayRouting",
            "chatTemplateKwargs",
            "chatTemplateArgs",
        ];
        if NESTED_MERGE_KEYS.contains(&key.as_str())
            && let (Some(Value::Object(base_value)), Value::Object(overlay_value)) =
                (base.get_mut(&key), &value)
        {
            base_value.extend(overlay_value.clone());
            continue;
        }
        base.insert(key, value);
    }
}

fn strip_json_comments(input: &str) -> Result<String, String> {
    #[derive(Clone, Copy)]
    enum State {
        Normal,
        String,
        LineComment,
        BlockComment,
    }

    let mut output = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    let mut state = State::Normal;
    let mut escaped = false;
    while let Some(character) = chars.next() {
        match state {
            State::Normal if character == '"' => {
                output.push(character);
                state = State::String;
            }
            State::Normal if character == '/' && chars.peek() == Some(&'/') => {
                chars.next();
                output.push_str("  ");
                state = State::LineComment;
            }
            State::Normal if character == '/' && chars.peek() == Some(&'*') => {
                chars.next();
                output.push_str("  ");
                state = State::BlockComment;
            }
            State::Normal => output.push(character),
            State::String => {
                output.push(character);
                if escaped {
                    escaped = false;
                } else if character == '\\' {
                    escaped = true;
                } else if character == '"' {
                    state = State::Normal;
                }
            }
            State::LineComment if character == '\n' => {
                output.push('\n');
                state = State::Normal;
            }
            State::LineComment => output.push(' '),
            State::BlockComment if character == '*' && chars.peek() == Some(&'/') => {
                chars.next();
                output.push_str("  ");
                state = State::Normal;
            }
            State::BlockComment if character == '\n' => output.push('\n'),
            State::BlockComment => output.push(' '),
        }
    }
    if matches!(state, State::BlockComment) {
        return Err("unterminated block comment".to_string());
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn json_comments_do_not_touch_urls_or_string_content() {
        let input = r#"{
          // comment
          "url": "https://example.test/a//b",
          "literal": "/* still text */" /* comment */
        }"#;
        let stripped = strip_json_comments(input).unwrap();
        let value: Value = serde_json::from_str(&stripped).unwrap();
        assert_eq!(value["url"], "https://example.test/a//b");
        assert_eq!(value["literal"], "/* still text */");
    }

    #[test]
    fn generated_schema_is_strict_and_carries_derived_constraints() {
        let schema = models_json_schema();
        let encoded = serde_json::to_string(&schema).unwrap();

        assert_eq!(schema["type"], "object");
        assert_eq!(schema["additionalProperties"], false);
        assert!(
            schema["required"]
                .as_array()
                .is_some_and(|required| { required.iter().any(|field| field == "providers") })
        );
        assert!(encoded.contains("\"minimum\":1"));
        assert!(encoded.contains("\"additionalProperties\":false"));
        assert!(encoded.contains("supportsFinishReason"));
        assert!(encoded.contains("thinkingTokenBudgetField"));
        assert!(encoded.contains("supportsExplicitPromptCacheMode"));
        assert!(encoded.contains("supportsMaxOutputTokens"));
        assert!(encoded.contains("promptCacheKeyMode"));
        assert!(encoded.contains("allowedFallbackModels"));
        assert!(encoded.contains("preferred_min_throughput"));
        assert!(encoded.contains("thinking.budget"));
        assert!(encoded.contains("inputLimits"));
        assert!(encoded.contains("jpegQuality"));
        assert!(encoded.contains("maxPerMessage"));
    }

    #[test]
    fn derived_validation_reports_nested_fields_before_compilation() {
        let parsed: ModelsFile = serde_json::from_str(
            r#"{
              "providers": {
                "custom": {
                  "baseUrl": "https://example.test",
                  "api": "openai-completions",
                  "models": [{
                    "id": " ",
                    "contextWindow": 0,
                    "thinkingLevelMap": { "unknown": "high" }
                  }]
                }
              }
            }"#,
        )
        .unwrap();

        let error = parsed.compile(&BTreeMap::new()).unwrap_err();
        assert!(error.contains("models[0].id"), "{error}");
        assert!(error.contains("context_window"), "{error}");
        assert!(error.contains("thinking_level_map"), "{error}");
    }

    #[test]
    fn compilation_converts_config_types_into_runtime_model_metadata() {
        let parsed: ModelsFile = serde_json::from_str(
            r#"{
              "providers": {
                "custom": {
                  "baseUrl": "https://example.test",
                  "api": "openai-completions",
                  "models": [{
                    "id": "vision",
                    "input": ["text", "image"],
                    "cost": {
                      "input": 1.0,
                      "output": 2.0,
                      "cacheRead": 0.5,
                      "cacheWrite": 0.75,
                      "tiers": [{
                        "inputTokensAbove": 100000,
                        "input": 3.0,
                        "output": 4.0,
                        "cacheRead": 1.0,
                        "cacheWrite": 1.5
                      }]
                    }
                  }]
                }
              }
            }"#,
        )
        .unwrap();

        let providers = parsed.compile(&BTreeMap::new()).unwrap();
        let model = &providers[0].models[0].spec;
        assert_eq!(model.input, vec![ModelInput::Text, ModelInput::Image]);
        assert_eq!(model.cost.input, 1.0);
        assert_eq!(model.cost.tiers[0].input_tokens_above, 100_000);
    }

    #[test]
    fn input_limits_compile_and_overrides_deep_merge_the_image_profile() {
        let input = serde_json::json!({"providers":{"custom":{
            "baseUrl":"https://example.test", "api":"openai-completions",
            "models":[{"id":"vision", "inputLimits":{
                "maxRequestBytes":123456, "images":{"maxPerMessage":4, "maxPerRequest":10,
                    "resize":{"maxWidth":1000,"maxHeight":800,"maxBytes":5000,"jpegQuality":80}}
            }}],
            "modelOverrides":{"vision":{"inputLimits":{"images":{"maxPerMessage":2,
                "resize":{"maxWidth":640,"jpegQuality":55}}}}}
        }}});
        let parsed: ModelsFile = serde_json::from_value(input).unwrap();
        let provider = parsed.compile(&BTreeMap::new()).unwrap().remove(0);
        let mut model = provider.models[0].spec.clone();
        assert_eq!(
            model
                .input_limits
                .unwrap()
                .images
                .unwrap()
                .resize
                .unwrap()
                .max_width,
            Some(1000)
        );
        apply_override(
            &mut model,
            &provider.model_overrides[&ModelId::new("vision")],
        );
        assert_eq!(
            serde_json::to_value(model.input_limits).unwrap(),
            serde_json::json!({
                "maxRequestBytes":123456, "images":{"maxPerMessage":2,"maxPerRequest":10,
                    "resize":{"maxWidth":640,"maxHeight":800,"maxBytes":5000,"jpegQuality":55}}
            })
        );
        let original = model.input_limits;
        apply_override(&mut model, &PreparedOverride::default());
        assert_eq!(model.input_limits, original);
        let empty = serde_json::from_value(serde_json::json!({"images":{"resize":{}}})).unwrap();
        assert_eq!(merge_input_limits(original, Some(empty)), original);
    }

    #[test]
    fn input_limits_validate_model_definitions_and_overrides() {
        for limits in [
            serde_json::json!({"maxRequestBytes":0}),
            serde_json::json!({"images":{"maxPerMessage":0}}),
            serde_json::json!({"images":{"maxPerRequest":0}}),
            serde_json::json!({"images":{"resize":{"maxWidth":0}}}),
            serde_json::json!({"images":{"resize":{"maxHeight":0}}}),
            serde_json::json!({"images":{"resize":{"maxBytes":0}}}),
            serde_json::json!({"images":{"resize":{"jpegQuality":0}}}),
            serde_json::json!({"images":{"resize":{"jpegQuality":101}}}),
        ] {
            for entry in [
                serde_json::json!({"models":[{"id":"vision","inputLimits":limits}]}),
                serde_json::json!({"modelOverrides":{"vision":{"inputLimits":limits}}}),
            ] {
                let parsed: ModelsFile =
                    serde_json::from_value(serde_json::json!({"providers":{"custom":entry}}))
                        .unwrap();
                let error = parsed.compile(&BTreeMap::new()).unwrap_err();
                assert!(error.contains("input_limits"), "{error}");
            }
        }
        // Pi accepts even an impossible positive limit; media produces an omission.
        assert!(
            validate_input_limits(
                &Some(
                    serde_json::from_value(serde_json::json!({
                        "images":{"resize":{"maxBytes":1,"jpegQuality":100}}
                    }))
                    .unwrap()
                ),
                &()
            )
            .is_ok()
        );
    }

    #[test]
    fn explicit_empty_headers_and_false_auth_header_are_valid_overlays() {
        let parsed: ModelsFile = serde_json::from_str(
            r#"{
              "providers": {
                "custom": { "authHeader": false },
                "headers-only": { "headers": {} }
              }
            }"#,
        )
        .unwrap();

        let providers = parsed.compile(&BTreeMap::new()).unwrap();
        assert_eq!(providers.len(), 2);
        assert_eq!(providers[0].auth_header, Some(false));
        assert!(providers[1].headers.is_empty());
    }

    #[test]
    fn compat_validation_rejects_unknown_nested_routing_fields() {
        let parsed: ModelsFile = serde_json::from_str(
            r#"{
              "providers": {
                "custom": {
                  "baseUrl": "https://example.test",
                  "api": "openai-completions",
                  "models": [{
                    "id": "model",
                    "compat": {
                      "openRouterRouting": {"unknown": true}
                    }
                  }]
                }
              }
            }"#,
        )
        .unwrap();

        let provider = parsed.compile(&BTreeMap::new()).unwrap().remove(0);
        let error = provider.compose_with_base(&[]).unwrap_err();
        assert!(error.contains("unknown field"), "{error}");
    }

    #[test]
    fn compat_preserves_unknown_extension_fields_for_every_supported_api() {
        for api in [
            OPENAI_COMPLETIONS_API,
            OPENAI_RESPONSES_API,
            ANTHROPIC_MESSAGES_API,
            GOOGLE_GENERATIVE_AI_API,
            GOOGLE_VERTEX_API,
            MISTRAL_CONVERSATIONS_API,
            AZURE_OPENAI_RESPONSES_API,
            BEDROCK_CONVERSE_STREAM_API,
        ] {
            let parsed: ModelsFile = serde_json::from_value(json!({
                "providers": {
                    "custom": {
                        "baseUrl": "https://example.test",
                        "api": api,
                        "compat": { "supportsTools": false },
                        "models": [{
                            "id": "model",
                            "compat": { "vendorCapability": "preserved" }
                        }]
                    }
                }
            }))
            .unwrap();

            let provider = parsed.compile(&BTreeMap::new()).unwrap().remove(0);
            let provider = provider.compose_with_base(&[]).unwrap();
            let compat = raw_to_value(provider.models[0].spec.compat.as_ref().unwrap());

            assert_eq!(compat["supportsTools"], false, "API {api}");
            assert_eq!(compat["vendorCapability"], "preserved", "API {api}");
        }

        let schema =
            serde_json::to_value(schemars::schema_for!(OpenAiCompletionsCompatSchema)).unwrap();

        assert_ne!(schema["additionalProperties"], false);
    }

    #[test]
    fn compat_merge_is_shallow_except_for_pi_nested_maps() {
        let merged = merge_compat(
            Some(json!({
                "openRouterRouting": {"only": ["base"], "order": ["base"]},
                "chatTemplateKwargs": {"base": 1},
                "ordinary": {"base": true}
            })),
            Some(json!({
                "openRouterRouting": {"order": ["override"]},
                "chatTemplateKwargs": {"override": 2},
                "ordinary": {"override": true}
            })),
        )
        .unwrap();

        assert_eq!(merged["openRouterRouting"]["only"][0], "base");
        assert_eq!(merged["openRouterRouting"]["order"][0], "override");
        assert_eq!(merged["chatTemplateKwargs"]["base"], 1);
        assert_eq!(merged["chatTemplateKwargs"]["override"], 2);
        assert!(merged["ordinary"].get("base").is_none());
        assert_eq!(merged["ordinary"]["override"], true);
    }

    #[test]
    fn schema_bom_empty_models_image_output_and_sampling_level_validation() {
        // BOM + top-level $schema + imageOutput cost override + new compat fields succeed
        let doc = "\u{feff}{\n  \"$schema\": \"https://pi.dev/schemas/models.schema.json\",\n  \"providers\": {\n    \"custom\": {\n      \"baseUrl\": \"https://example.test/v1\",\n      \"api\": \"anthropic-messages\",\n      \"compat\": {\"supportsMessageThreads\": true, \"supportsMidConvoEffort\": true, \"sessionAffinityFormat\": \"openrouter\", \"sendSessionMetadataUserId\": true},\n      \"models\": [{\"id\": \"m1\", \"cost\": {\"input\": 1, \"output\": 2, \"cacheRead\": 0, \"cacheWrite\": 0, \"imageOutput\": 10}}],\n      \"modelOverrides\": {\"m1\": {\"cost\": {\"imageOutput\": 12}}}\n    }\n  }\n}";
        let providers = compile_models_document("models.json", doc, &BTreeMap::new()).unwrap();
        let composed = providers[0].compose_with_base(&[]).unwrap();
        assert_eq!(composed.models[0].spec.cost.image_output, Some(12.0));

        // Empty `"models": []` with no other fields is rejected (matches legacy/pi)
        let empty_models = r#"{"providers":{"empty":{"models":[]}}}"#;
        assert!(compile_models_document("models.json", empty_models, &BTreeMap::new()).is_err());

        // Invalid thinking level key in samplingParamsByThinkingLevel is rejected
        let bad_level = r#"{"providers":{"custom":{"baseUrl":"https://example.test/v1","api":"openai-completions","models":[{"id":"m1","samplingParamsByThinkingLevel":{"ultra":{"temperature":0.1}}}]}}}"#;
        assert!(compile_models_document("models.json", bad_level, &BTreeMap::new()).is_err());
    }
}

impl PreparedModel {
    pub(crate) fn catalog(&self) -> AnyModelSpec {
        let m = &self.spec;
        match self.kind {
            ModelType::Chat => AnyModelSpec::Chat(m.clone()),
            ModelType::Classifier => AnyModelSpec::Classifier(ClassifierModelSpec {
                provider: m.provider.clone(),
                id: m.id.clone(),
                name: m.name.clone(),
                api: m.api.clone(),
                base_url: m.base_url.clone(),
                input: m.input.clone(),
                input_limits: m.input_limits,
                cost: m.cost.clone(),
                context_window: m.context_window,
                headers: self.catalog_headers.clone(),
                compat: m.compat.clone(),
            }),
            ModelType::Image => AnyModelSpec::Image(ImageModelSpec {
                provider: m.provider.clone(),
                id: m.id.clone(),
                name: m.name.clone(),
                api: m.api.clone(),
                base_url: m.base_url.clone(),
                input: m.input.clone(),
                input_limits: m.input_limits,
                output: self.output.clone(),
                cost: m.cost.clone(),
                headers: self.catalog_headers.clone(),
            }),
        }
    }
    pub(crate) fn from_catalog(value: AnyModelSpec) -> Self {
        let kind = value.model_type();
        let (spec, output, headers) = match value {
            AnyModelSpec::Chat(m) => (m, Vec::new(), BTreeMap::new()),
            AnyModelSpec::Classifier(m) => {
                let mut spec = ModelSpec::new(m.provider, m.id, m.name, m.api);
                spec.base_url = m.base_url;
                spec.input = m.input;
                spec.input_limits = m.input_limits;
                spec.cost = m.cost;
                spec.context_window = m.context_window;
                spec.compat = m.compat;
                (spec, Vec::new(), m.headers)
            }
            AnyModelSpec::Image(m) => {
                let mut spec = ModelSpec::new(m.provider, m.id, m.name, m.api);
                spec.base_url = m.base_url;
                spec.input = m.input;
                spec.input_limits = m.input_limits;
                spec.cost = m.cost;
                (spec, m.output, m.headers)
            }
        };
        Self {
            catalog_headers: headers.clone(),
            kind,
            output,
            id: spec.id.clone(),
            spec,
            headers,
        }
    }
}

fn validate_model(model: &PreparedModel) -> Result<(), String> {
    let kind = match model.spec.api.as_str() {
        "typesafe-system-one"
        | "cloudflare-workers-ai-system-one"
        | "openai-decisions"
        | "llama-cpp-classify"
        | "pi-decision" => ModelType::Classifier,
        "openrouter-images" | "openrouter-chat-images" | "pi-image" => ModelType::Image,
        _ => ModelType::Chat,
    };
    if model.kind != kind {
        return Err(format!(
            "provider {}, model {}: API {} is incompatible with model type {:?}",
            model.spec.provider, model.id, model.spec.api, model.kind
        ));
    }
    if model.kind == ModelType::Image
        && (!model.output.contains(&ModelInput::Image) || model.output.is_empty())
    {
        return Err(format!(
            "image model {} must include image output",
            model.id
        ));
    }
    Ok(())
}

#[cfg(test)]
mod typed_model_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn model_types_have_independent_identity_and_inherit_their_own_api() {
        let value = json!({"models":[
            {"id":"same","type":"chat","api":"openai-completions","baseUrl":"http://chat"},
            {"id":"same","type":"classifier","api":"typesafe-system-one","baseUrl":"http://classifier"},
            {"id":"same","type":"image","api":"openrouter-images","baseUrl":"http://images","output":["image","text"]}
        ]});
        let provider = compile_extension_provider(&"mixed".into(), value, &BTreeMap::new())
            .unwrap()
            .compose_with_base(&[])
            .unwrap();
        assert_eq!(
            provider.models.iter().map(|m| m.kind).collect::<Vec<_>>(),
            vec![ModelType::Chat, ModelType::Classifier, ModelType::Image]
        );
        assert!(
            matches!(provider.models[2].catalog(),AnyModelSpec::Image(m) if m.output==vec![ModelInput::Image,ModelInput::Text])
        );
        let overlay = compile_extension_provider(
            &"mixed".into(),
            json!({"models":[{"id":"new","type":"classifier"}]}),
            &BTreeMap::new(),
        )
        .unwrap();
        let composed = overlay.compose_prepared(&provider.models, true).unwrap();
        assert_eq!(composed.models[0].spec.api, "typesafe-system-one");
        assert_eq!(
            composed.models[0].spec.base_url.as_deref(),
            Some("http://classifier")
        );
    }

    #[test]
    fn specialized_catalog_projection_preserves_supported_base_metadata() {
        let value = json!({"models":[
            {"id":"judge","type":"classifier","api":"typesafe-system-one",
                "baseUrl":"https://classifier.test/v1","input":["text","image"],
                "inputLimits":{"maxRequestBytes":4096,"images":{"maxPerRequest":2}},
                "contextWindow":64000,"headers":{"X-Model":"judge"},
                "compat":{"imageInput":"images"}},
            {"id":"artist","type":"image","api":"openrouter-images",
                "baseUrl":"https://images.test/v1","input":["text","image"],
                "inputLimits":{"images":{"resize":{"maxWidth":2048,"jpegQuality":90}}},
                "output":["image","text"],"headers":{"X-Model":"artist"}}
        ]});
        let provider = compile_extension_provider(&"mixed".into(), value, &BTreeMap::new())
            .unwrap()
            .compose_with_base(&[])
            .unwrap();

        assert_eq!(provider.models[0].headers["X-Model"], "judge");
        assert_eq!(provider.models[1].headers["X-Model"], "artist");
        let mut classifier = provider.models[0].catalog();
        assert!(matches!(&classifier, AnyModelSpec::Classifier(model)
            if model.context_window == 64_000
                && model.input_limits.unwrap().max_request_bytes == Some(4096)
                && model.headers.is_empty()
                && raw_to_value(model.compat.as_ref().unwrap())["imageInput"] == "images"));
        // Public provider metadata survives reconstruction, while configured
        // request headers above remain private (legacy provider-composer).
        if let AnyModelSpec::Classifier(model) = &mut classifier {
            model
                .headers
                .insert("X-Registered".into(), "classifier".into());
        }
        assert_eq!(
            PreparedModel::from_catalog(classifier.clone()).catalog(),
            classifier
        );

        let mut image = provider.models[1].catalog();
        assert!(matches!(&image, AnyModelSpec::Image(model)
            if model.output == vec![ModelInput::Image, ModelInput::Text]
                && model.input_limits.unwrap().images.unwrap().resize.unwrap().max_width == Some(2048)
                && model.headers.is_empty()));
        if let AnyModelSpec::Image(model) = &mut image {
            model.headers.insert("X-Registered".into(), "image".into());
        }
        assert_eq!(PreparedModel::from_catalog(image.clone()).catalog(), image);
    }

    #[test]
    fn api_type_mismatch_and_duplicate_typed_identity_reject_generation() {
        let invalid = compile_extension_provider(
            &"mixed".into(),
            json!({"baseUrl":"http://local","api":"typesafe-system-one","models":[{"id":"same"}]}),
            &BTreeMap::new(),
        )
        .unwrap();
        assert!(
            invalid
                .compose_with_base(&[])
                .unwrap_err()
                .contains("incompatible")
        );
        let result = compile_extension_provider(
            &"mixed".into(),
            json!({"models":[{"id":"same","type":"image"},{"id":"same","type":"image"}]}),
            &BTreeMap::new(),
        );
        assert!(result.is_err());
    }
}
