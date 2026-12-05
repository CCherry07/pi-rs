//! Model and request sampling-parameter resolution matching `legacy/pi/packages/ai/src/api/simple-options.ts`.

use std::collections::BTreeMap;
use std::sync::Arc;

use pi_core::{ModelSpec, ThinkingLevel};
use serde_json::value::RawValue;

/// Resolves effective free-form sampling parameters for OpenAI-compatible requests.
///
/// Precedence (lowest to highest):
/// 1. `model_spec.sampling_params`
/// 2. `model_spec.sampling_params_by_thinking_level[effective_thinking_level]`
///    where `effective_thinking_level = model_spec.clamp_thinking_level(thinking_level)`
/// 3. explicit `request_params`
pub fn resolve_sampling_params(
    model_spec: Option<&ModelSpec>,
    thinking_level: ThinkingLevel,
    request_params: &BTreeMap<String, Arc<RawValue>>,
) -> BTreeMap<String, Arc<RawValue>> {
    let mut resolved = match model_spec {
        Some(spec) => {
            let mut params = spec.sampling_params.clone();
            let effective_level = spec.clamp_thinking_level(thinking_level);
            if let Some(overrides) = spec
                .sampling_params_by_thinking_level
                .as_ref()
                .and_then(|levels| levels.get(effective_level.as_str()))
            {
                params.extend(overrides.clone());
            }
            params
        }
        None => BTreeMap::new(),
    };
    resolved.extend(request_params.clone());
    resolved
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(json: &str) -> Arc<RawValue> {
        Arc::from(RawValue::from_string(json.to_string()).expect("valid json"))
    }

    #[test]
    fn layers_model_defaults_clamped_level_overrides_and_request_params() {
        let mut base = BTreeMap::new();
        base.insert("top_p".to_string(), raw("0.9"));
        base.insert("presence_penalty".to_string(), raw("0.1"));

        let mut high = BTreeMap::new();
        high.insert("top_p".to_string(), raw("0.95"));
        high.insert("seed".to_string(), raw("42"));

        let mut by_level = BTreeMap::new();
        by_level.insert("high".to_string(), high);

        let mut spec = ModelSpec::new("openai", "test-model", "Test", "openai-completions");
        spec.base_url = Some("https://api.openai.com/v1".to_string());
        spec.reasoning = true;
        spec.sampling_params = base;
        spec.sampling_params_by_thinking_level = Some(by_level);

        let mut req = BTreeMap::new();
        req.insert("seed".to_string(), raw("7"));

        // Max clamps to High when xhigh/max are not explicitly mapped.
        let resolved = resolve_sampling_params(Some(&spec), ThinkingLevel::Max, &req);
        assert_eq!(resolved["presence_penalty"].get(), "0.1");
        assert_eq!(resolved["top_p"].get(), "0.95");
        assert_eq!(resolved["seed"].get(), "7");
    }
}
