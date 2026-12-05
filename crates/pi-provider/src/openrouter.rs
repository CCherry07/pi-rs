//! Shared OpenRouter detection, attribution headers, billed cost accounting, and
//! `native_finish_reason` handling matching `legacy/pi/packages/ai/src/utils/openrouter-*.ts`.

use std::collections::BTreeMap;

use pi_core::Usage;
use serde_json::Value;

use crate::headers::insert_header;

pub const OPENROUTER_REFERER: &str = "https://pi.dev";
pub const OPENROUTER_TITLE: &str = "pi";
pub const OPENROUTER_CATEGORIES: &str = "cli-agent";

/// Returns `true` when the request targets OpenRouter by provider ID or host URL.
pub fn is_openrouter_endpoint(provider: &str, base_url: Option<&str>) -> bool {
    provider == "openrouter"
        || base_url.is_some_and(|url| url.to_ascii_lowercase().contains("openrouter.ai"))
}

/// Adds Pi's default OpenRouter attribution headers without overwriting caller-supplied values.
pub fn insert_openrouter_attribution_headers(headers: &mut BTreeMap<String, String>) {
    let has_header = |headers: &BTreeMap<String, String>, name: &str| {
        headers.keys().any(|key| key.eq_ignore_ascii_case(name))
    };
    if !has_header(headers, "HTTP-Referer") {
        insert_header(headers, "HTTP-Referer", OPENROUTER_REFERER);
    }
    if !has_header(headers, "X-OpenRouter-Title") {
        insert_header(headers, "X-OpenRouter-Title", OPENROUTER_TITLE);
    }
    if !has_header(headers, "X-OpenRouter-Categories") {
        insert_header(headers, "X-OpenRouter-Categories", OPENROUTER_CATEGORIES);
    }
}

fn valid_cost(value: Option<&Value>) -> Option<f64> {
    value
        .and_then(Value::as_f64)
        .filter(|cost| cost.is_finite() && *cost >= 0.0)
}

/// Replaces catalog-calculated `usage.cost.total` with OpenRouter's billed cost when the
/// streamed usage payload includes complete, valid accounting (`cost`, `is_byok`, `cost_details`).
pub fn apply_openrouter_reported_cost(usage: &mut Usage, raw_usage: &Value) {
    let Some(cost) = valid_cost(raw_usage.get("cost")) else {
        return;
    };
    match raw_usage.get("is_byok").and_then(Value::as_bool) {
        Some(false) => {
            usage.cost.total = cost;
            usage.cost.total_from_provider = Some(true);
        }
        Some(true) => {
            let Some(details) = raw_usage.get("cost_details").and_then(Value::as_object) else {
                return;
            };
            let upstream = if let Some(total) = valid_cost(details.get("upstream_inference_cost")) {
                total
            } else if details
                .get("upstream_inference_cost")
                .is_none_or(Value::is_null)
            {
                let (Some(prompt), Some(completion)) = (
                    valid_cost(details.get("upstream_inference_prompt_cost")),
                    valid_cost(details.get("upstream_inference_completions_cost")),
                ) else {
                    return;
                };
                prompt + completion
            } else {
                return;
            };
            if !upstream.is_finite() || upstream < 0.0 {
                return;
            }
            usage.cost.total = cost + upstream;
            usage.cost.total_from_provider = Some(true);
        }
        None => {}
    }
}

/// Reads OpenRouter's `native_finish_reason` extension field from a chat completion choice.
pub fn read_openrouter_native_finish_reason(choice: &Value) -> Option<&str> {
    choice
        .get("native_finish_reason")
        .and_then(Value::as_str)
        .filter(|reason| !reason.is_empty())
}

/// Combines OpenAI `finish_reason` and OpenRouter `native_finish_reason` into Pi's
/// `raw_stop_reason` format (`"stop.MALFORMED_RESPONSE"`).
pub fn combine_openrouter_raw_stop_reason(finish_reason: &str, native_reason: &str) -> String {
    if native_reason == finish_reason {
        finish_reason.to_string()
    } else {
        format!("{finish_reason}.{native_reason}")
    }
}

/// Returns a retryable error message when OpenRouter maps an upstream `MALFORMED_RESPONSE`
/// with no visible text or tool calls to `finish_reason: "stop"`.
pub fn openrouter_empty_stop_error(
    finish_reason: &str,
    native_reason: &str,
    has_visible_output: bool,
) -> Option<String> {
    if finish_reason == "stop"
        && native_reason.eq_ignore_ascii_case("malformed_response")
        && !has_visible_output
    {
        Some(format!(
            "OpenRouter returned an empty response (native_finish_reason: {native_reason})"
        ))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn openrouter_cost_handles_standard_and_byok_accounting() {
        let mut usage = Usage::default();
        apply_openrouter_reported_cost(&mut usage, &json!({"cost": 0.0125, "is_byok": false}));
        assert_eq!(usage.cost.total, 0.0125);
        assert_eq!(usage.cost.total_from_provider, Some(true));

        let mut byok = Usage::default();
        apply_openrouter_reported_cost(
            &mut byok,
            &json!({
                "cost": 0.001,
                "is_byok": true,
                "cost_details": {
                    "upstream_inference_cost": null,
                    "upstream_inference_prompt_cost": 0.02,
                    "upstream_inference_completions_cost": 0.03
                }
            }),
        );
        assert!((byok.cost.total - 0.051).abs() < 1e-12);
        assert_eq!(byok.cost.total_from_provider, Some(true));

        let mut incomplete = Usage::default();
        apply_openrouter_reported_cost(
            &mut incomplete,
            &json!({"cost": 0.001, "is_byok": true, "cost_details": null}),
        );
        assert_eq!(incomplete.cost.total_from_provider, None);
    }

    #[test]
    fn openrouter_flags_empty_malformed_response_stops() {
        assert!(openrouter_empty_stop_error("stop", "MALFORMED_RESPONSE", false).is_some());
        assert!(openrouter_empty_stop_error("stop", "MALFORMED_RESPONSE", true).is_none());
        assert_eq!(
            combine_openrouter_raw_stop_reason("stop", "MALFORMED_RESPONSE"),
            "stop.MALFORMED_RESPONSE"
        );
    }
}
