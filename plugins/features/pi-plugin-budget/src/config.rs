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
        let amount_i64 =
            i64::try_from(amount).map_err(|_| format!("window duration '{raw}' is too large"))?;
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

#[derive(Debug, Clone, PartialEq)]
pub enum ConfigLoadState {
    Inactive,
    Active {
        config: BudgetConfig,
        stale_warning: Option<String>,
    },
    FailedStartup(String),
}

pub trait BudgetConfigStore: Send + Sync {
    fn load(&self) -> ConfigLoadState;
    fn update(
        &self,
        mutate: &mut dyn FnMut(&mut BudgetConfig) -> Result<(), String>,
    ) -> Result<BudgetConfig, String>;
}

#[derive(Debug, Default)]
pub struct InMemoryBudgetConfigStore {
    state: std::sync::RwLock<Option<BudgetConfig>>,
}

impl InMemoryBudgetConfigStore {
    pub fn new(initial: Option<BudgetConfig>) -> Self {
        Self {
            state: std::sync::RwLock::new(initial),
        }
    }
}

impl BudgetConfigStore for InMemoryBudgetConfigStore {
    fn load(&self) -> ConfigLoadState {
        let guard = self
            .state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match guard.as_ref() {
            Some(cfg) if cfg.enabled && cfg.has_rules() => ConfigLoadState::Active {
                config: cfg.clone(),
                stale_warning: None,
            },
            _ => ConfigLoadState::Inactive,
        }
    }

    fn update(
        &self,
        mutate: &mut dyn FnMut(&mut BudgetConfig) -> Result<(), String>,
    ) -> Result<BudgetConfig, String> {
        let mut guard = self
            .state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut next = guard.clone().unwrap_or_default();
        mutate(&mut next)?;
        next.validate()?;
        *guard = Some(next.clone());
        Ok(next)
    }
}

#[cfg(feature = "sqlite")]
struct CachedFileConfig {
    initialized: bool,
    last_fingerprint: Option<u64>,
    last_valid: Option<BudgetConfig>,
    current_state: ConfigLoadState,
}

#[cfg(feature = "sqlite")]
pub struct FileBudgetConfigStore {
    path: std::path::PathBuf,
    cache: std::sync::Mutex<CachedFileConfig>,
}

#[cfg(feature = "sqlite")]
fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash ^ (bytes.len() as u64)
}

#[cfg(feature = "sqlite")]
impl FileBudgetConfigStore {
    pub fn new(path: impl Into<std::path::PathBuf>) -> Self {
        let store = Self {
            path: path.into(),
            cache: std::sync::Mutex::new(CachedFileConfig {
                initialized: false,
                last_fingerprint: None,
                last_valid: None,
                current_state: ConfigLoadState::Inactive,
            }),
        };
        let _ = store.load();
        store
    }

    pub fn path(&self) -> &std::path::Path {
        &self.path
    }

    fn refresh_locked(&self, cache: &mut CachedFileConfig) -> ConfigLoadState {
        match std::fs::read(&self.path) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                cache.initialized = true;
                cache.last_fingerprint = None;
                cache.last_valid = None;
                cache.current_state = ConfigLoadState::Inactive;
                ConfigLoadState::Inactive
            }
            Err(err) => {
                cache.initialized = true;
                cache.last_fingerprint = None;
                let next = match &cache.last_valid {
                    Some(valid) if valid.enabled && valid.has_rules() => ConfigLoadState::Active {
                        config: valid.clone(),
                        stale_warning: Some(format!(
                            "failed to read {}: {err}; retaining last valid budget config",
                            self.path.display()
                        )),
                    },
                    _ => ConfigLoadState::FailedStartup(format!(
                        "failed to read {}: {err}",
                        self.path.display()
                    )),
                };
                cache.current_state = next.clone();
                next
            }
            Ok(bytes) => {
                let fp = fnv1a_64(&bytes);
                if cache.initialized && cache.last_fingerprint == Some(fp) {
                    return cache.current_state.clone();
                }
                let parsed = std::str::from_utf8(&bytes)
                    .map_err(|err| format!("invalid UTF-8: {err}"))
                    .and_then(BudgetConfig::from_json_str);
                let next = match parsed {
                    Ok(cfg) => {
                        cache.last_valid = Some(cfg.clone());
                        if cfg.enabled && cfg.has_rules() {
                            ConfigLoadState::Active {
                                config: cfg,
                                stale_warning: None,
                            }
                        } else {
                            ConfigLoadState::Inactive
                        }
                    }
                    Err(err) => match &cache.last_valid {
                        Some(valid) if valid.enabled && valid.has_rules() => {
                            ConfigLoadState::Active {
                                config: valid.clone(),
                                stale_warning: Some(format!(
                                    "invalid {}: {err}; retaining last valid budget config",
                                    self.path.display()
                                )),
                            }
                        }
                        _ => ConfigLoadState::FailedStartup(format!(
                            "invalid {}: {err}",
                            self.path.display()
                        )),
                    },
                };
                cache.initialized = true;
                cache.last_fingerprint = Some(fp);
                cache.current_state = next.clone();
                next
            }
        }
    }
}

#[cfg(feature = "sqlite")]
static TMP_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

#[cfg(feature = "sqlite")]
impl BudgetConfigStore for FileBudgetConfigStore {
    fn load(&self) -> ConfigLoadState {
        let mut guard = self
            .cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.refresh_locked(&mut guard)
    }

    fn update(
        &self,
        mutate: &mut dyn FnMut(&mut BudgetConfig) -> Result<(), String>,
    ) -> Result<BudgetConfig, String> {
        use std::io::Write;

        let mut guard = self
            .cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let ConfigLoadState::FailedStartup(err) = self.refresh_locked(&mut guard) {
            return Err(format!(
                "cannot modify budget while {} has startup errors ({err}); fix or remove the file first",
                self.path.display()
            ));
        }
        let mut next = guard.last_valid.clone().unwrap_or_default();
        mutate(&mut next)?;
        next.validate()?;

        let mut serialized = serde_json::to_string_pretty(&next)
            .map_err(|err| format!("failed to serialize budget config: {err}"))?;
        serialized.push('\n');
        let bytes = serialized.as_bytes();

        if let Some(parent) = self.path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent).map_err(|err| {
                format!(
                    "failed to create budget directory {}: {err}",
                    parent.display()
                )
            })?;
        }
        let seq = TMP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let tmp_path = self
            .path
            .with_extension(format!("json.tmp.{}.{seq}", std::process::id()));

        let write_result = (|| -> Result<(), String> {
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = options.open(&tmp_path).map_err(|err| {
                format!(
                    "failed to create temp budget file {}: {err}",
                    tmp_path.display()
                )
            })?;
            file.write_all(bytes).map_err(|err| {
                format!(
                    "failed to write temp budget file {}: {err}",
                    tmp_path.display()
                )
            })?;
            file.sync_all().map_err(|err| {
                format!(
                    "failed to sync temp budget file {}: {err}",
                    tmp_path.display()
                )
            })?;
            drop(file);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o600))
                    .map_err(|err| format!("failed to chmod {}: {err}", tmp_path.display()))?;
            }
            std::fs::rename(&tmp_path, &self.path).map_err(|err| {
                format!(
                    "failed to replace budget config {}: {err}",
                    self.path.display()
                )
            })?;
            Ok(())
        })();

        if let Err(err) = write_result {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(err);
        }

        guard.initialized = true;
        guard.last_fingerprint = Some(fnv1a_64(bytes));
        guard.last_valid = Some(next.clone());
        guard.current_state = if next.enabled && next.has_rules() {
            ConfigLoadState::Active {
                config: next.clone(),
                stale_warning: None,
            }
        } else {
            ConfigLoadState::Inactive
        };
        Ok(next)
    }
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

    #[cfg(feature = "sqlite")]
    #[test]
    fn file_config_store_startup_malformed_fails_closed_while_midsession_corruption_retains_last_valid()
     {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("budget.json");

        // 1. Absent file -> Inactive.
        let absent_store = FileBudgetConfigStore::new(&path);
        assert_eq!(absent_store.load(), ConfigLoadState::Inactive);

        // 2. Malformed at startup -> FailedStartup.
        std::fs::write(&path, "{oops").unwrap();
        let startup_bad = FileBudgetConfigStore::new(&path);
        assert!(matches!(
            startup_bad.load(),
            ConfigLoadState::FailedStartup(ref msg) if msg.contains("budget.json")
        ));

        // 3. Valid startup, then corrupted mid-session -> retains last valid Active config + stale_warning.
        std::fs::write(
            &path,
            r#"{"enabled":true,"global":{"start":"2026-12-01","end":"2026-12-31","limitUsd":200.0}}"#,
        )
        .unwrap();
        let live_store = FileBudgetConfigStore::new(&path);
        assert!(matches!(
            live_store.load(),
            ConfigLoadState::Active { ref config, stale_warning: None }
                if config.global.as_ref().unwrap().limit_usd == 200.0
        ));

        std::fs::write(&path, "{broken json during edit!!").unwrap();
        match live_store.load() {
            ConfigLoadState::Active {
                config,
                stale_warning: Some(warn),
            } => {
                assert_eq!(config.global.as_ref().unwrap().limit_usd, 200.0);
                assert!(warn.contains("retaining last valid"));
            }
            other => panic!("expected retained active config with warning, got {other:?}"),
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            live_store
                .update(&mut |cfg| {
                    cfg.global.as_mut().unwrap().limit_usd = 250.0;
                    Ok(())
                })
                .unwrap();
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[cfg(feature = "sqlite")]
    #[test]
    fn failed_startup_refuses_update_without_clobbering_malformed_budget_json() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("budget.json");
        let malformed =
            r#"{"enabled":true,"global":{"start":"2026-12-01","end":"2026-12-31","limitUsd":200.0"#;
        std::fs::write(&path, malformed).unwrap();

        let store = FileBudgetConfigStore::new(&path);
        assert!(matches!(store.load(), ConfigLoadState::FailedStartup(_)));

        // Neither `/budget off` nor `/budget on` style updates may overwrite the user's broken file or disarm fail-closed mode.
        assert!(
            store
                .update(&mut |cfg| {
                    cfg.enabled = false;
                    Ok(())
                })
                .is_err()
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), malformed);
        assert!(matches!(store.load(), ConfigLoadState::FailedStartup(_)));
    }
}
