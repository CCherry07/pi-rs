use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::window::{resolve_rule_cycle, resolve_timezone};

pub const DEFAULT_WARN_AT: f64 = 0.8;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UnpricedPolicy {
    #[default]
    Warn,
    Ignore,
    Block,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DurationUnit {
    Hours,
    Days,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowDuration {
    amount: u64,
    unit: DurationUnit,
}

impl WindowDuration {
    pub fn parse(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        if trimmed.len() < 2 {
            return Err(format!(
                "invalid window duration '{raw}': expected '<N>h' or '<N>d'"
            ));
        }
        let (digits, unit_str) = trimmed.split_at(trimmed.len() - 1);
        let unit = match unit_str {
            "h" | "H" => DurationUnit::Hours,
            "d" | "D" => DurationUnit::Days,
            _ => {
                return Err(format!(
                    "invalid window duration '{raw}': unit must be 'h' or 'd'"
                ));
            }
        };
        let amount: u64 = digits.parse().map_err(|_| {
            format!("invalid window duration '{raw}': amount must be a positive integer")
        })?;
        if amount == 0 {
            return Err(format!(
                "invalid window duration '{raw}': amount must be greater than zero"
            ));
        }
        let unit_ms: i64 = match unit {
            DurationUnit::Hours => 3_600_000,
            DurationUnit::Days => 86_400_000,
        };
        let amount_i64 = i64::try_from(amount)
            .map_err(|_| format!("window duration '{raw}' is too large"))?;
        if amount_i64.checked_mul(unit_ms).is_none() {
            return Err(format!("window duration '{raw}' overflows milliseconds"));
        }
        Ok(Self { amount, unit })
    }

    pub fn ms(self) -> i64 {
        let unit_ms: i64 = match self.unit {
            DurationUnit::Hours => 3_600_000,
            DurationUnit::Days => 86_400_000,
        };
        (self.amount as i64) * unit_ms
    }
}

impl fmt::Display for WindowDuration {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let suffix = match self.unit {
            DurationUnit::Hours => "h",
            DurationUnit::Days => "d",
        };
        write!(f, "{}{suffix}", self.amount)
    }
}

impl Serialize for WindowDuration {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for WindowDuration {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowRule {
    pub length: WindowDuration,
    pub limit_usd: f64,
}

const fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BudgetRule {
    pub start: String,
    pub end: String,
    #[serde(default = "default_true")]
    pub auto_renew: bool,
    pub limit_usd: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window: Option<WindowRule>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BudgetConfig {
    pub enabled: bool,
    pub warn_at: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timezone: Option<String>,
    #[serde(default)]
    pub unpriced_models: UnpricedPolicy,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub global: Option<BudgetRule>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub providers: BTreeMap<String, BudgetRule>,
}

impl Default for BudgetConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            warn_at: DEFAULT_WARN_AT,
            timezone: None,
            unpriced_models: UnpricedPolicy::Warn,
            global: None,
            providers: BTreeMap::new(),
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawBudgetConfig {
    #[serde(rename = "$schema", default)]
    _schema: Option<String>,
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    warn_at: Option<f64>,
    #[serde(default)]
    timezone: Option<String>,
    #[serde(default)]
    unpriced_models: Option<UnpricedPolicy>,
    #[serde(default)]
    global: Option<BudgetRule>,
    #[serde(default)]
    providers: BTreeMap<String, BudgetRule>,
}

impl BudgetConfig {
    pub fn from_json_str(raw: &str) -> Result<Self, String> {
        let parsed: RawBudgetConfig =
            serde_json::from_str(raw).map_err(|err| format!("invalid budget JSON: {err}"))?;
        let has_rules = parsed.global.is_some() || !parsed.providers.is_empty();
        let config = Self {
            enabled: parsed.enabled.unwrap_or(has_rules),
            warn_at: parsed.warn_at.unwrap_or(DEFAULT_WARN_AT),
            timezone: parsed.timezone,
            unpriced_models: parsed.unpriced_models.unwrap_or_default(),
            global: parsed.global,
            providers: parsed.providers,
        };
        config.validate()?;
        Ok(config)
    }

    pub fn validate(&self) -> Result<(), String> {
        if !self.warn_at.is_finite() || self.warn_at <= 0.0 || self.warn_at > 1.0 {
            return Err(format!(
                "warnAt must be a finite number in (0.0, 1.0], got {}",
                self.warn_at
            ));
        }
        let tz = resolve_timezone(self.timezone.as_deref())?;
        if let Some(rule) = &self.global {
            validate_rule("global", rule, tz)?;
        }
        for (provider_id, rule) in &self.providers {
            if provider_id.trim().is_empty() {
                return Err("providers keys must not be empty".to_string());
            }
            validate_rule(&format!("providers.{provider_id}"), rule, tz)?;
        }
        Ok(())
    }

    pub fn has_rules(&self) -> bool {
        self.global.is_some() || !self.providers.is_empty()
    }
}

fn validate_rule(
    scope: &str,
    rule: &BudgetRule,
    tz: crate::window::BudgetTimezone,
) -> Result<(), String> {
    if !rule.limit_usd.is_finite() || rule.limit_usd < 0.0 {
        return Err(format!(
            "{scope}.limitUsd must be a finite non-negative number, got {}",
            rule.limit_usd
        ));
    }
    if let Some(window) = &rule.window {
        if !window.limit_usd.is_finite() || window.limit_usd < 0.0 {
            return Err(format!(
                "{scope}.window.limitUsd must be a finite non-negative number, got {}",
                window.limit_usd
            ));
        }
        if window.length.ms() <= 0 {
            return Err(format!("{scope}.window.length must be positive"));
        }
    }
    resolve_rule_cycle(rule, tz, 0).map_err(|err| format!("{scope}: {err}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_validation_rejects_inverted_dates_invalid_warn_at_and_negative_limits() {
        let inverted = r#"{
            "global": { "start": "2026-12-31", "end": "2026-12-01", "limitUsd": 200.0 }
        }"#;
        assert!(BudgetConfig::from_json_str(inverted).is_err());

        let zero_warn = r#"{
            "warnAt": 0.0,
            "global": { "start": "2026-12-01", "end": "2026-12-31", "limitUsd": 200.0 }
        }"#;
        assert!(BudgetConfig::from_json_str(zero_warn).is_err());

        let high_warn = r#"{
            "warnAt": 1.5,
            "global": { "start": "2026-12-01", "end": "2026-12-31", "limitUsd": 200.0 }
        }"#;
        assert!(BudgetConfig::from_json_str(high_warn).is_err());

        let neg_limit = r#"{
            "global": { "start": "2026-12-01", "end": "2026-12-31", "limitUsd": -1.0 }
        }"#;
        assert!(BudgetConfig::from_json_str(neg_limit).is_err());

        let zero_win = r#"{
            "global": {
                "start": "2026-12-01",
                "end": "2026-12-31",
                "limitUsd": 200.0,
                "window": { "length": "0d", "limitUsd": 30.0 }
            }
        }"#;
        assert!(BudgetConfig::from_json_str(zero_win).is_err());

        let bad_tz = r#"{
            "timezone": "Mars/Olympus_Mons",
            "global": { "start": "2026-12-01", "end": "2026-12-31", "limitUsd": 200.0 }
        }"#;
        assert!(BudgetConfig::from_json_str(bad_tz).is_err());
    }

    #[test]
    fn omitted_enabled_defaults_true_when_rules_exist_and_false_when_empty() {
        let with_rule = BudgetConfig::from_json_str(
            r#"{
                "global": {
                    "start": "2026-12-01",
                    "end": "2026-12-31",
                    "limitUsd": 200.0,
                    "window": { "length": "7d", "limitUsd": 30.0 }
                }
            }"#,
        )
        .unwrap();
        assert!(with_rule.enabled);
        assert_eq!(with_rule.warn_at, 0.8);
        assert_eq!(with_rule.unpriced_models, UnpricedPolicy::Warn);
        assert_eq!(
            with_rule
                .global
                .as_ref()
                .unwrap()
                .window
                .as_ref()
                .unwrap()
                .length
                .ms(),
            7 * 86_400_000
        );

        let empty = BudgetConfig::from_json_str("{}").unwrap();
        assert!(!empty.enabled);
    }
}
