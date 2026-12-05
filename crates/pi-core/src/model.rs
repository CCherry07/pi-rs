use std::collections::BTreeMap;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

use crate::{DeferredHandle, ModelId, ProviderId, Usage, UsageCost};

/// Exact provider/model pair selected for one runtime.
///
/// This value carries selection identity only. Catalogue metadata and routing
/// credentials remain generation-local responsibilities of the owning host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelSelection {
    pub provider: ProviderId,
    pub model_id: ModelId,
}

impl ModelSelection {
    pub fn new(provider: impl Into<ProviderId>, model_id: impl Into<ModelId>) -> Self {
        Self {
            provider: provider.into(),
            model_id: model_id.into(),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ModelInput {
    #[default]
    Text,
    Image,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelCost {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_write: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_output: Option<f64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tiers: Vec<ModelCostTier>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelCostTier {
    pub input_tokens_above: u64,
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_write: f64,
}

impl ModelCost {
    /// Calculates Pi-compatible per-request cost from token usage.
    ///
    /// Pricing is expressed per million tokens. A tier replaces every rate
    /// for the whole request when total input usage is strictly greater than
    /// its threshold; the highest matching threshold wins. Anthropic's
    /// one-hour cache writes are charged at twice the selected input rate.
    pub fn calculate(&self, usage: &Usage) -> UsageCost {
        let total_input = usage
            .input
            .saturating_add(usage.cache_read)
            .saturating_add(usage.cache_write);
        let tier = self
            .tiers
            .iter()
            .filter(|tier| total_input > tier.input_tokens_above)
            .max_by_key(|tier| tier.input_tokens_above);
        let (input_rate, output_rate, cache_read_rate, cache_write_rate) = tier.map_or(
            (self.input, self.output, self.cache_read, self.cache_write),
            |tier| (tier.input, tier.output, tier.cache_read, tier.cache_write),
        );
        let long_cache_write = usage.cache_write_1h.unwrap_or(0).min(usage.cache_write);
        let short_cache_write = usage.cache_write.saturating_sub(long_cache_write);
        let image_tokens = match self.image_output {
            Some(_) => usage.output.min(usage.image_output.unwrap_or(usage.output)),
            None => 0,
        };
        let text_output_tokens = usage.output.saturating_sub(image_tokens);
        let per_million = 1_000_000.0;
        let input = input_rate * usage.input as f64 / per_million;
        let output = (output_rate * text_output_tokens as f64
            + self.image_output.unwrap_or(0.0) * image_tokens as f64)
            / per_million;
        let cache_read = cache_read_rate * usage.cache_read as f64 / per_million;
        let cache_write = (cache_write_rate * short_cache_write as f64
            + input_rate * 2.0 * long_cache_write as f64)
            / per_million;
        UsageCost {
            total_from_provider: Some(false),
            input,
            output,
            cache_read,
            cache_write,
            total: input + output + cache_read + cache_write,
        }
    }
}

/// Cache-safe image profile applied before an image enters conversation history.
/// Missing fields use the media processor's defaults.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelImageResizeOptions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_height: Option<u32>,
    /// Exclusive base64-encoded payload limit, not the source file size.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_bytes: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jpeg_quality: Option<u8>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelImageInputLimits {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resize: Option<ModelImageResizeOptions>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_per_message: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_per_request: Option<usize>,
}

/// Provider-neutral input constraints contributed by the model catalog.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelInputLimits {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_request_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub images: Option<ModelImageInputLimits>,
}

/// Best-effort prompt cache lifetimes in seconds for known retention tiers.
/// Configuration validation belongs to the catalog owner.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelPromptCache {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub short: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub long: Option<f64>,
}

/// Per-thinking-level request body fields; values remain provider-defined JSON.
pub type ModelSamplingParamsByThinkingLevel = BTreeMap<String, BTreeMap<String, Arc<RawValue>>>;

/// Immutable model metadata contributed by a provider/catalog plugin.
///
/// Routing credentials and resolved headers deliberately stay inside the
/// provider adapter; snapshots are safe to expose to selectors and sessions.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelSpec {
    pub provider: ProviderId,
    pub id: ModelId,
    pub name: String,
    pub api: String,
    pub base_url: Option<String>,
    pub reasoning: bool,
    pub input: Vec<ModelInput>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_limits: Option<ModelInputLimits>,
    /// Rare cache hints are boxed so ordinary catalog entries stay compact.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_cache: Option<Box<ModelPromptCache>>,
    pub cost: ModelCost,
    pub context_window: u64,
    pub max_tokens: u64,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub thinking_level_map: BTreeMap<String, Option<String>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub sampling_params: BTreeMap<String, Arc<RawValue>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sampling_params_by_thinking_level: Option<ModelSamplingParamsByThinkingLevel>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compat: Option<Arc<RawValue>>,
}

impl PartialEq for ModelSpec {
    fn eq(&self, other: &Self) -> bool {
        self.provider == other.provider
            && self.id == other.id
            && self.name == other.name
            && self.api == other.api
            && self.base_url == other.base_url
            && self.reasoning == other.reasoning
            && self.input == other.input
            && self.input_limits == other.input_limits
            && self.prompt_cache == other.prompt_cache
            && self.cost == other.cost
            && self.context_window == other.context_window
            && self.max_tokens == other.max_tokens
            && self.thinking_level_map == other.thinking_level_map
            && document_map_eq(&self.sampling_params, &other.sampling_params)
            && option_nested_document_map_eq(
                &self.sampling_params_by_thinking_level,
                &other.sampling_params_by_thinking_level,
            )
            && option_document_eq(&self.compat, &other.compat)
    }
}

impl ModelSpec {
    pub fn new(
        provider: impl Into<ProviderId>,
        id: impl Into<ModelId>,
        name: impl Into<String>,
        api: impl Into<String>,
    ) -> Self {
        Self {
            provider: provider.into(),
            id: id.into(),
            name: name.into(),
            api: api.into(),
            base_url: None,
            reasoning: false,
            input: vec![ModelInput::Text],
            input_limits: None,
            prompt_cache: None,
            cost: ModelCost::default(),
            context_window: 128_000,
            max_tokens: 16_384,
            thinking_level_map: BTreeMap::new(),
            sampling_params: BTreeMap::new(),
            sampling_params_by_thinking_level: None,
            compat: None,
        }
    }

    /// Whether this model accepts the product's semantic thinking level.
    ///
    /// Missing map entries use Pi's common reasoning defaults. The extended
    /// `xhigh` and `max` levels require an explicit catalogue mapping.
    pub fn supports_thinking_level(&self, level: ThinkingLevel) -> bool {
        if !self.reasoning {
            return level == ThinkingLevel::Off;
        }
        match self.thinking_level_map.get(level.as_str()) {
            Some(None) => false,
            Some(Some(_)) => true,
            None => !matches!(level, ThinkingLevel::XHigh | ThinkingLevel::Max),
        }
    }

    /// Returns Pi's ordered thinking choices after applying this model's map.
    pub fn supported_thinking_levels(&self) -> Vec<ThinkingLevel> {
        ThinkingLevel::ALL
            .iter()
            .copied()
            .filter(|level| self.supports_thinking_level(*level))
            .collect()
    }

    /// Clamps a requested level using Pi's upward-first, then downward search.
    pub fn clamp_thinking_level(&self, requested: ThinkingLevel) -> ThinkingLevel {
        if self.supports_thinking_level(requested) {
            return requested;
        }
        let requested_index = ThinkingLevel::ALL
            .iter()
            .position(|level| *level == requested)
            .unwrap_or_default();
        ThinkingLevel::ALL[requested_index..]
            .iter()
            .chain(ThinkingLevel::ALL[..requested_index].iter().rev())
            .copied()
            .find(|level| self.supports_thinking_level(*level))
            .unwrap_or(ThinkingLevel::Off)
    }
}

#[cfg(test)]
mod cost_tests {
    use super::*;

    fn cost() -> ModelCost {
        ModelCost {
            input: 1.0,
            output: 2.0,
            cache_read: 0.25,
            cache_write: 1.25,
            image_output: None,
            tiers: vec![
                ModelCostTier {
                    input_tokens_above: 100,
                    input: 3.0,
                    output: 4.0,
                    cache_read: 0.5,
                    cache_write: 3.75,
                },
                ModelCostTier {
                    input_tokens_above: 200,
                    input: 5.0,
                    output: 6.0,
                    cache_read: 1.0,
                    cache_write: 6.25,
                },
            ],
        }
    }

    #[test]
    fn input_limits_are_optional_and_round_trip_with_pi_field_names() {
        let model = ModelSpec::new("test", "test", "Test", "test");
        let mut value = serde_json::to_value(&model).unwrap();
        assert!(value.get("inputLimits").is_none());
        assert_eq!(
            serde_json::from_value::<ModelSpec>(value.clone()).unwrap(),
            model
        );
        let limits = serde_json::json!({
            "maxRequestBytes": 20_000_000,
            "images": {"maxPerMessage": 10, "maxPerRequest": 50,
                "resize": {"maxWidth": 1568, "maxHeight": 1568, "maxBytes": 4_000_000, "jpegQuality": 85}}
        });
        value["inputLimits"] = limits.clone();
        let model: ModelSpec = serde_json::from_value(value).unwrap();
        assert_eq!(
            model
                .input_limits
                .unwrap()
                .images
                .unwrap()
                .resize
                .unwrap()
                .max_width,
            Some(1568)
        );
        assert_eq!(serde_json::to_value(model).unwrap()["inputLimits"], limits);
    }

    #[test]
    fn cost_tiers_use_total_input_strictly_above_the_highest_threshold() {
        let exactly = Usage {
            input: 50,
            cache_read: 25,
            cache_write: 25,
            output: 10,
            ..Usage::default()
        };
        let above = Usage {
            input: 51,
            ..exactly.clone()
        };
        let highest = Usage {
            input: 151,
            ..exactly.clone()
        };

        assert_eq!(cost().calculate(&exactly).input, 0.000_05);
        assert_eq!(cost().calculate(&above).input, 0.000_153);
        assert_eq!(cost().calculate(&highest).input, 0.000_755);
    }

    #[test]
    fn one_hour_cache_writes_use_twice_the_selected_input_rate() {
        let usage = Usage {
            input: 100,
            output: 20,
            cache_read: 40,
            cache_write: 80,
            cache_write_1h: Some(30),
            ..Usage::default()
        };
        let calculated = cost().calculate(&usage);

        assert_eq!(calculated.input, 0.000_5);
        assert_eq!(calculated.output, 0.000_12);
        assert_eq!(calculated.cache_read, 0.000_04);
        assert_eq!(calculated.cache_write, 0.000_612_5);
        assert_eq!(calculated.total, 0.001_272_5);
    }

    #[test]
    fn image_output_pricing_splits_image_and_text_tokens_with_full_output_fallback() {
        let mut model_cost = cost();
        model_cost.image_output = Some(10.0);
        let split = model_cost.calculate(&Usage {
            output: 100,
            image_output: Some(30),
            ..Usage::default()
        });
        assert!((split.output - (70.0 * 2.0 + 30.0 * 10.0) / 1_000_000.0).abs() < 1e-12);
        let unsplit = model_cost.calculate(&Usage {
            output: 100,
            ..Usage::default()
        });
        assert!((unsplit.output - (100.0 * 10.0) / 1_000_000.0).abs() < 1e-12);
    }

    #[test]
    fn thinking_support_uses_reasoning_and_explicit_extended_levels() {
        let mut model = ModelSpec::new("test", "reasoning", "Reasoning", "test");
        assert!(model.supports_thinking_level(ThinkingLevel::Off));
        assert!(!model.supports_thinking_level(ThinkingLevel::Low));
        assert_eq!(model.supported_thinking_levels(), vec![ThinkingLevel::Off]);
        assert_eq!(
            model.clamp_thinking_level(ThinkingLevel::High),
            ThinkingLevel::Off
        );

        model.reasoning = true;
        assert!(model.supports_thinking_level(ThinkingLevel::Low));
        assert!(!model.supports_thinking_level(ThinkingLevel::Max));
        model
            .thinking_level_map
            .insert("max".to_string(), Some("max".to_string()));
        assert!(model.supports_thinking_level(ThinkingLevel::Max));
        model.thinking_level_map.insert("off".to_string(), None);
        assert!(!model.supports_thinking_level(ThinkingLevel::Off));
        model.thinking_level_map.insert("minimal".to_string(), None);
        model.thinking_level_map.insert("low".to_string(), None);
        model.thinking_level_map.insert("medium".to_string(), None);
        assert_eq!(
            model.clamp_thinking_level(ThinkingLevel::Low),
            ThinkingLevel::High
        );
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum StopReason {
    #[default]
    Stop,
    Pending,
    Length,
    ToolUse,
    Error,
    Aborted,
    Deferred,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThinkingLevel {
    #[default]
    Off,
    Minimal,
    Low,
    Medium,
    High,
    XHigh,
    Max,
}

impl ThinkingLevel {
    pub const ALL: [Self; 7] = [
        Self::Off,
        Self::Minimal,
        Self::Low,
        Self::Medium,
        Self::High,
        Self::XHigh,
        Self::Max,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
            Self::Max => "max",
        }
    }
}

/// Optional current-settings overrides for token-budget based reasoning APIs.
/// Providers with native effort levels may ignore these values.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThinkingBudgets {
    pub minimal: Option<u64>,
    pub low: Option<u64>,
    pub medium: Option<u64>,
    pub high: Option<u64>,
}

impl ThinkingBudgets {
    pub const fn for_level(self, level: ThinkingLevel) -> Option<u64> {
        match level {
            ThinkingLevel::Off => None,
            ThinkingLevel::Minimal => self.minimal,
            ThinkingLevel::Low => self.low,
            ThinkingLevel::Medium => self.medium,
            ThinkingLevel::High | ThinkingLevel::XHigh | ThinkingLevel::Max => self.high,
        }
    }
}

impl std::str::FromStr for ThinkingLevel {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "off" => Ok(Self::Off),
            "minimal" => Ok(Self::Minimal),
            "low" => Ok(Self::Low),
            "medium" => Ok(Self::Medium),
            "high" => Ok(Self::High),
            "xhigh" => Ok(Self::XHigh),
            "max" => Ok(Self::Max),
            other => Err(format!("unknown thinking level: {other}")),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResponseMetadata {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_thinking_level: Option<String>,
    pub provider: ProviderId,
    pub model: ModelId,
    pub api: String,
    #[serde(rename = "timestamp")]
    pub timestamp_ms: i64,
    pub response_model: Option<String>,
    pub response_id: Option<String>,
    pub diagnostics: Option<Vec<Arc<RawValue>>>,
    pub deferred: Option<DeferredHandle>,
    pub raw_stop_reason: Option<String>,
    pub end_turn: Option<bool>,
}

impl PartialEq for ResponseMetadata {
    fn eq(&self, other: &Self) -> bool {
        self.provider_thinking_level == other.provider_thinking_level
            && self.provider == other.provider
            && self.model == other.model
            && self.api == other.api
            && self.timestamp_ms == other.timestamp_ms
            && self.response_model == other.response_model
            && self.response_id == other.response_id
            && option_document_vec_eq(&self.diagnostics, &other.diagnostics)
            && self.deferred == other.deferred
            && self.raw_stop_reason == other.raw_stop_reason
            && self.end_turn == other.end_turn
    }
}

impl Eq for ResponseMetadata {}

impl ResponseMetadata {
    pub fn new(
        provider: ProviderId,
        model: ModelId,
        api: impl Into<String>,
        timestamp_ms: i64,
    ) -> Self {
        Self {
            provider_thinking_level: None,
            provider,
            model,
            api: api.into(),
            timestamp_ms,
            response_model: None,
            response_id: None,
            diagnostics: None,
            deferred: None,
            raw_stop_reason: None,
            end_turn: None,
        }
    }
}

fn option_document_eq(left: &Option<Arc<RawValue>>, right: &Option<Arc<RawValue>>) -> bool {
    match (left, right) {
        (Some(left), Some(right)) => left.get() == right.get(),
        (None, None) => true,
        _ => false,
    }
}

fn option_document_vec_eq(
    left: &Option<Vec<Arc<RawValue>>>,
    right: &Option<Vec<Arc<RawValue>>>,
) -> bool {
    match (left, right) {
        (Some(left), Some(right)) => {
            left.len() == right.len()
                && left
                    .iter()
                    .zip(right)
                    .all(|(left, right)| left.get() == right.get())
        }
        (None, None) => true,
        _ => false,
    }
}

fn document_map_eq(
    left: &BTreeMap<String, Arc<RawValue>>,
    right: &BTreeMap<String, Arc<RawValue>>,
) -> bool {
    left.len() == right.len()
        && left.iter().all(|(name, left)| {
            right
                .get(name)
                .is_some_and(|right| left.get() == right.get())
        })
}

fn option_nested_document_map_eq(
    left: &Option<ModelSamplingParamsByThinkingLevel>,
    right: &Option<ModelSamplingParamsByThinkingLevel>,
) -> bool {
    match (left, right) {
        (Some(left), Some(right)) => {
            left.len() == right.len()
                && left.iter().all(|(name, left)| {
                    right
                        .get(name)
                        .is_some_and(|right| document_map_eq(left, right))
                })
        }
        (None, None) => true,
        _ => false,
    }
}
