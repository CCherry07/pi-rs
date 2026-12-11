use std::collections::HashSet;
#[cfg(feature = "sqlite")]
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};

use pi_core::{ModelCost, Usage};

use crate::clock::Clock;
use crate::config::{BudgetConfig, BudgetConfigStore, BudgetRule, ConfigLoadState, UnpricedPolicy};
use crate::store::{AlertKind, BudgetStore, CalibrationEntry, ProviderOriginBreakdown, SpendEvent};
use crate::subscription::SubscriptionClassifier;
use crate::window::{
    ActiveCycle, BudgetTimezone, ResolvedCycle, resolve_rule_cycle, resolve_timezone,
};

pub const GUEST_SANITIZED_BUDGET_MESSAGE: &str =
    "Service budget limit reached; the administrator has been notified.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BudgetAlert {
    pub scope_key: String,
    pub kind: AlertKind,
    pub owner_message: String,
    pub guest_sanitized_message: String,
}

pub type BudgetAlertSink = Arc<dyn Fn(BudgetAlert) + Send + Sync>;

#[derive(Debug, Clone)]
pub struct BudgetCheckRequest {
    pub provider_id: String,
    pub model_id: String,
    pub model_cost: Option<ModelCost>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BudgetRejection {
    pub scope_key: String,
    pub reason: String,
    pub stale_config_warning: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BudgetPostUsageOutcome {
    pub warnings: Vec<String>,
    pub footer_status: Option<String>,
}

struct EvaluatedRule {
    scope_key: String,
    scope_label: String,
    rule: BudgetRule,
    cycle: ActiveCycle,
    cycle_spend: f64,
    window_spend: Option<f64>,
}

impl EvaluatedRule {
    fn cycle_remaining(&self) -> f64 {
        (self.rule.limit_usd - self.cycle_spend).max(0.0)
    }

    fn effective_remaining(&self) -> f64 {
        let cycle_rem = self.cycle_remaining();
        match (&self.rule.window, self.window_spend) {
            (Some(win), Some(w_spend)) => cycle_rem.min((win.limit_usd - w_spend).max(0.0)),
            _ => cycle_rem,
        }
    }

    fn max_utilization(&self) -> f64 {
        let cycle_ratio = if self.rule.limit_usd <= 0.0 {
            1.0
        } else {
            self.cycle_spend / self.rule.limit_usd
        };
        let win_ratio = match (&self.rule.window, self.window_spend) {
            (Some(win), Some(w_spend)) => {
                if win.limit_usd <= 0.0 {
                    1.0
                } else {
                    w_spend / win.limit_usd
                }
            }
            _ => 0.0,
        };
        cycle_ratio.max(win_ratio)
    }
}

type LedgerFactory = Box<dyn Fn() -> Result<Arc<dyn BudgetStore>, String> + Send + Sync>;
type ScopedRule<'a> = (String, String, Option<&'a str>, &'a BudgetRule);
type WarnLatchKey = (String, String, i64, AlertKind);

pub struct BudgetService {
    config_store: Arc<dyn BudgetConfigStore>,
    ledger_factory: LedgerFactory,
    ledger_cache: Mutex<Option<Arc<dyn BudgetStore>>>,
    clock: Arc<dyn Clock>,
    subscriptions: Arc<dyn SubscriptionClassifier>,
    alert_sink: RwLock<Option<BudgetAlertSink>>,
    session_warn_latches: Mutex<HashSet<WarnLatchKey>>,
    session_unpriced_latches: Mutex<HashSet<(String, String, String)>>,
}

impl BudgetService {
    pub fn new(
        config_store: Arc<dyn BudgetConfigStore>,
        ledger_store: Result<Arc<dyn BudgetStore>, String>,
        clock: Arc<dyn Clock>,
        subscriptions: Arc<dyn SubscriptionClassifier>,
    ) -> Arc<Self> {
        let initial = ledger_store;
        Arc::new(Self {
            config_store,
            ledger_factory: Box::new(move || initial.clone()),
            ledger_cache: Mutex::new(None),
            clock,
            subscriptions,
            alert_sink: RwLock::new(None),
            session_warn_latches: Mutex::new(HashSet::new()),
            session_unpriced_latches: Mutex::new(HashSet::new()),
        })
    }

    #[cfg(feature = "sqlite")]
    pub fn from_agent_dir(agent_dir: impl Into<PathBuf>) -> Arc<Self> {
        let agent_dir = agent_dir.into();
        let config_store = Arc::new(crate::config::FileBudgetConfigStore::new(
            agent_dir.join("budget.json"),
        ));
        let db_path = agent_dir.join("budget.db");
        let subscriptions = Arc::new(crate::subscription::AgentDirSubscriptionClassifier::new(
            &agent_dir,
        ));
        Arc::new(Self {
            config_store,
            ledger_factory: Box::new(move || {
                crate::store::SqliteBudgetStore::open(&db_path)
                    .map(|store| Arc::new(store) as Arc<dyn BudgetStore>)
            }),
            ledger_cache: Mutex::new(None),
            clock: Arc::new(crate::clock::SystemClock),
            subscriptions,
            alert_sink: RwLock::new(None),
            session_warn_latches: Mutex::new(HashSet::new()),
            session_unpriced_latches: Mutex::new(HashSet::new()),
        })
    }

    pub fn with_alert_sink(self: &Arc<Self>, sink: BudgetAlertSink) -> Arc<Self> {
        *self
            .alert_sink
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(sink);
        Arc::clone(self)
    }

    pub fn config_store(&self) -> &Arc<dyn BudgetConfigStore> {
        &self.config_store
    }

    pub fn clock(&self) -> &Arc<dyn Clock> {
        &self.clock
    }

    fn ledger(&self) -> Result<Arc<dyn BudgetStore>, String> {
        let mut guard = self
            .ledger_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(store) = guard.as_ref() {
            return Ok(Arc::clone(store));
        }
        let opened = (self.ledger_factory)()?;
        *guard = Some(Arc::clone(&opened));
        Ok(opened)
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_persistent_alert(
        &self,
        store: &dyn BudgetStore,
        scope_key: &str,
        cycle_start_ms: i64,
        kind: AlertKind,
        now_ms: i64,
        limit_usd: f64,
        owner_message: String,
    ) {
        let sink = self
            .alert_sink
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let Some(sink) = sink else {
            return;
        };
        if store
            .try_fire_alert_latch(scope_key, cycle_start_ms, kind, now_ms, limit_usd)
            .unwrap_or(false)
        {
            sink(BudgetAlert {
                scope_key: scope_key.to_string(),
                kind,
                owner_message,
                guest_sanitized_message: GUEST_SANITIZED_BUDGET_MESSAGE.to_string(),
            });
        }
    }

    fn applicable_rules<'a>(
        &self,
        config: &'a BudgetConfig,
        provider_id: &str,
    ) -> (bool, Vec<ScopedRule<'a>>) {
        let is_sub = !provider_id.is_empty() && self.subscriptions.is_subscription(provider_id);
        let mut rules = Vec::new();
        if !is_sub && let Some(global) = &config.global {
            rules.push(("global".to_string(), "global".to_string(), None, global));
        }
        if !provider_id.is_empty()
            && let Some((key, rule)) = config.providers.get_key_value(provider_id)
        {
            rules.push((
                format!("provider:{key}"),
                format!("provider '{key}'"),
                Some(key.as_str()),
                rule,
            ));
        }
        (is_sub, rules)
    }

    pub fn check_pre_flight(
        &self,
        request: &BudgetCheckRequest,
    ) -> Result<Option<String>, BudgetRejection> {
        let (config, stale_warning) = match self.config_store.load() {
            ConfigLoadState::Inactive => return Ok(None),
            ConfigLoadState::FailedStartup(err) => {
                return Err(BudgetRejection {
                    scope_key: "global".into(),
                    reason: format!("Budget limit reached (fail-closed config error): {err}"),
                    stale_config_warning: None,
                });
            }
            ConfigLoadState::Active {
                config,
                stale_warning,
            } => (config, stale_warning),
        };

        let (is_sub, rules) = self.applicable_rules(&config, &request.provider_id);
        if rules.is_empty() {
            return Ok(stale_warning);
        }

        if config.unpriced_models == UnpricedPolicy::Block
            && !is_sub
            && !model_has_pricing(request.model_cost.as_ref())
        {
            let model_display = if request.provider_id.is_empty() {
                "<unknown>".to_string()
            } else {
                format!("{}/{}", request.provider_id, request.model_id)
            };
            return Err(BudgetRejection {
                scope_key: rules[0].0.clone(),
                reason: format!(
                    "Budget gate blocked unpriced model {model_display}: configure model pricing or set unpricedModels to \"warn\"."
                ),
                stale_config_warning: stale_warning,
            });
        }

        let store = self.ledger().map_err(|err| BudgetRejection {
            scope_key: "global".into(),
            reason: format!("Budget limit reached (fail-closed ledger error): {err}"),
            stale_config_warning: stale_warning.clone(),
        })?;
        let tz = resolve_timezone(config.timezone.as_deref()).map_err(|err| BudgetRejection {
            scope_key: "global".into(),
            reason: format!("Budget limit reached (invalid timezone): {err}"),
            stale_config_warning: stale_warning.clone(),
        })?;
        let now_ms = self.clock.now_ms();

        for (scope_key, scope_label, provider_filter, rule) in rules {
            match resolve_rule_cycle(rule, tz, now_ms) {
                Err(err) => {
                    return Err(BudgetRejection {
                        scope_key,
                        reason: format!("Budget limit reached ({scope_label} invalid rule): {err}"),
                        stale_config_warning: stale_warning,
                    });
                }
                Ok(ResolvedCycle::Scheduled { .. }) => continue,
                Ok(ResolvedCycle::Expired {
                    starts_at_ms,
                    ended_label,
                }) => {
                    let msg = format!(
                        "Budget limit reached ({scope_label}): budget cycle ended on {ended_label} (autoRenew is false). Update dates via /budget set or disable via /budget off."
                    );
                    self.emit_persistent_alert(
                        store.as_ref(),
                        &scope_key,
                        starts_at_ms,
                        AlertKind::Expired,
                        now_ms,
                        rule.limit_usd,
                        msg.clone(),
                    );
                    return Err(BudgetRejection {
                        scope_key,
                        reason: msg,
                        stale_config_warning: stale_warning,
                    });
                }
                Ok(ResolvedCycle::Active(cycle)) => {
                    let evaluated = self
                        .evaluate_active_rule(
                            store.as_ref(),
                            &scope_key,
                            &scope_label,
                            provider_filter,
                            rule,
                            cycle,
                        )
                        .map_err(|err| BudgetRejection {
                            scope_key: scope_key.clone(),
                            reason: format!(
                                "Budget limit reached (fail-closed ledger query error): {err}"
                            ),
                            stale_config_warning: stale_warning.clone(),
                        })?;

                    if evaluated.cycle_spend >= rule.limit_usd {
                        let msg = format!(
                            "Budget limit reached ({scope_label} cycle {} ~ {}): ${:.2} / ${:.2}. Adjust via /budget limit <usd> or /budget off.",
                            evaluated.cycle.start_label,
                            evaluated.cycle.end_label,
                            evaluated.cycle_spend,
                            rule.limit_usd
                        );
                        self.emit_persistent_alert(
                            store.as_ref(),
                            &scope_key,
                            evaluated.cycle.start_ms,
                            AlertKind::BlockedCycle,
                            now_ms,
                            rule.limit_usd,
                            msg.clone(),
                        );
                        return Err(BudgetRejection {
                            scope_key,
                            reason: msg,
                            stale_config_warning: stale_warning,
                        });
                    }

                    if let (Some(win), Some(w_spend)) = (&rule.window, evaluated.window_spend)
                        && w_spend >= win.limit_usd
                    {
                        let msg = format!(
                            "Budget limit reached ({scope_label} {} window): ${:.2} / ${:.2} (cycle remaining ${:.2}). Adjust via /budget window <usd>.",
                            win.length,
                            w_spend,
                            win.limit_usd,
                            evaluated.cycle_remaining()
                        );
                        self.emit_persistent_alert(
                            store.as_ref(),
                            &scope_key,
                            evaluated.cycle.start_ms,
                            AlertKind::BlockedWindow,
                            now_ms,
                            win.limit_usd,
                            msg.clone(),
                        );
                        return Err(BudgetRejection {
                            scope_key,
                            reason: msg,
                            stale_config_warning: stale_warning,
                        });
                    }
                }
            }
        }

        Ok(stale_warning)
    }

    fn evaluate_active_rule(
        &self,
        store: &dyn BudgetStore,
        scope_key: &str,
        scope_label: &str,
        provider_filter: Option<&str>,
        rule: &BudgetRule,
        cycle: ActiveCycle,
    ) -> Result<EvaluatedRule, String> {
        let raw_cycle = store.sum_spend(provider_filter, cycle.start_ms, cycle.end_exclusive_ms)?;
        let cal = store.sum_calibrations(scope_key, cycle.start_ms)?;
        let cycle_raw = raw_cycle + cal;
        let cycle_spend = if cycle_raw <= 0.0 { 0.0 } else { cycle_raw };
        let window_spend = match cycle.window_bounds {
            Some((w_start, w_end)) => {
                let w_end_excl = w_end.saturating_add(1).min(cycle.end_exclusive_ms);
                let w_raw = store.sum_spend(provider_filter, w_start, w_end_excl)?;
                Some(if w_raw <= 0.0 { 0.0 } else { w_raw })
            }
            None => None,
        };
        Ok(EvaluatedRule {
            scope_key: scope_key.to_string(),
            scope_label: scope_label.to_string(),
            rule: rule.clone(),
            cycle,
            cycle_spend,
            window_spend,
        })
    }

    pub fn record_usage_and_evaluate(
        &self,
        session_key: &str,
        run_id: Option<&str>,
        origin: &str,
        provider_id: &str,
        model_id: &str,
        usage: &Usage,
    ) -> BudgetPostUsageOutcome {
        if usage.total_tokens == 0 && usage.cost.total <= 0.0 {
            return BudgetPostUsageOutcome {
                warnings: Vec::new(),
                footer_status: self.footer_status_text(Some(provider_id)),
            };
        }

        let (config, stale_warning) = match self.config_store.load() {
            ConfigLoadState::Inactive => return BudgetPostUsageOutcome::default(),
            ConfigLoadState::FailedStartup(err) => {
                return BudgetPostUsageOutcome {
                    warnings: vec![err],
                    footer_status: Some("[BLOCKED] budget error".into()),
                };
            }
            ConfigLoadState::Active {
                config,
                stale_warning,
            } => (config, stale_warning),
        };

        let mut warnings = Vec::new();
        if let Some(w) = stale_warning {
            warnings.push(w);
        }

        let store = match self.ledger() {
            Ok(store) => store,
            Err(err) => {
                warnings.push(format!("Budget ledger write failed: {err}"));
                return BudgetPostUsageOutcome {
                    warnings,
                    footer_status: Some("[BLOCKED] budget ledger error".into()),
                };
            }
        };

        let is_sub = !provider_id.is_empty() && self.subscriptions.is_subscription(provider_id);
        let now_ms = self.clock.now_ms();
        let event = SpendEvent {
            timestamp_ms: now_ms,
            provider_id: provider_id.to_string(),
            model_id: model_id.to_string(),
            is_subscription: is_sub,
            session_id: (!session_key.is_empty()).then(|| session_key.to_string()),
            run_id: run_id.map(str::to_owned),
            origin: origin.to_string(),
            input_tokens: usage.input,
            output_tokens: usage.output,
            cache_read_tokens: usage.cache_read,
            cache_write_tokens: usage.cache_write,
            cost_usd: usage.cost.total.max(0.0),
            cost_from_provider: usage.cost.total_from_provider == Some(true),
        };
        if let Err(err) = store.record_spend(&event) {
            warnings.push(format!("Budget ledger write failed: {err}"));
            return BudgetPostUsageOutcome {
                warnings,
                footer_status: Some("[BLOCKED] budget ledger error".into()),
            };
        }

        let (_, applicable) = self.applicable_rules(&config, provider_id);
        if !applicable.is_empty()
            && config.unpriced_models == UnpricedPolicy::Warn
            && !is_sub
            && usage.total_tokens > 0
            && usage.cost.total == 0.0
            && usage.cost.total_from_provider != Some(true)
        {
            let newly_warned = self
                .session_unpriced_latches
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert((
                    session_key.to_string(),
                    provider_id.to_string(),
                    model_id.to_string(),
                ));
            if newly_warned {
                warnings.push(format!(
                    "Budget warning: model {provider_id}/{model_id} reported $0.00 for {} tokens (no pricing configured); budget spend is not being deducted.",
                    usage.total_tokens
                ));
            }
        }

        if let Ok(tz) = resolve_timezone(config.timezone.as_deref()) {
            for (scope_key, scope_label, provider_filter, rule) in applicable {
                if let Ok(ResolvedCycle::Active(cycle)) = resolve_rule_cycle(rule, tz, now_ms)
                    && let Ok(ev) = self.evaluate_active_rule(
                        store.as_ref(),
                        &scope_key,
                        &scope_label,
                        provider_filter,
                        rule,
                        cycle,
                    )
                {
                    self.check_thresholds_after_spend(
                        store.as_ref(),
                        session_key,
                        now_ms,
                        config.warn_at,
                        &ev,
                        &mut warnings,
                    );
                }
            }
        }

        BudgetPostUsageOutcome {
            warnings,
            footer_status: self.footer_status_text(Some(provider_id)),
        }
    }

    fn check_thresholds_after_spend(
        &self,
        store: &dyn BudgetStore,
        session_key: &str,
        now_ms: i64,
        warn_at: f64,
        ev: &EvaluatedRule,
        warnings: &mut Vec<String>,
    ) {
        let cycle_warn_usd = ev.rule.limit_usd * warn_at;
        if ev.cycle_spend >= ev.rule.limit_usd {
            let msg = format!(
                "Budget limit reached ({} cycle {} ~ {}): ${:.2} / ${:.2}.",
                ev.scope_label,
                ev.cycle.start_label,
                ev.cycle.end_label,
                ev.cycle_spend,
                ev.rule.limit_usd
            );
            self.emit_persistent_alert(
                store,
                &ev.scope_key,
                ev.cycle.start_ms,
                AlertKind::BlockedCycle,
                now_ms,
                ev.rule.limit_usd,
                msg,
            );
        } else if ev.rule.limit_usd > 0.0 && ev.cycle_spend >= cycle_warn_usd {
            let pct = (ev.cycle_spend / ev.rule.limit_usd) * 100.0;
            let msg = format!(
                "Budget warning ({} cycle): ${:.2} / ${:.2} ({pct:.0}%).",
                ev.scope_label, ev.cycle_spend, ev.rule.limit_usd
            );
            if self.try_fire_session_warn(
                session_key,
                &ev.scope_key,
                ev.cycle.start_ms,
                AlertKind::WarnCycle,
            ) {
                warnings.push(msg.clone());
            }
            self.emit_persistent_alert(
                store,
                &ev.scope_key,
                ev.cycle.start_ms,
                AlertKind::WarnCycle,
                now_ms,
                ev.rule.limit_usd,
                msg,
            );
        }

        if let (Some(win), Some(w_spend)) = (&ev.rule.window, ev.window_spend) {
            let win_warn_usd = win.limit_usd * warn_at;
            if w_spend >= win.limit_usd {
                let msg = format!(
                    "Budget limit reached ({} {} window): ${:.2} / ${:.2} (cycle remaining ${:.2}).",
                    ev.scope_label,
                    win.length,
                    w_spend,
                    win.limit_usd,
                    ev.cycle_remaining()
                );
                self.emit_persistent_alert(
                    store,
                    &ev.scope_key,
                    ev.cycle.start_ms,
                    AlertKind::BlockedWindow,
                    now_ms,
                    win.limit_usd,
                    msg,
                );
            } else if win.limit_usd > 0.0 && w_spend >= win_warn_usd {
                let pct = (w_spend / win.limit_usd) * 100.0;
                let msg = format!(
                    "Budget warning ({} {} window): ${:.2} / ${:.2} ({pct:.0}%).",
                    ev.scope_label, win.length, w_spend, win.limit_usd
                );
                if self.try_fire_session_warn(
                    session_key,
                    &ev.scope_key,
                    ev.cycle.start_ms,
                    AlertKind::WarnWindow,
                ) {
                    warnings.push(msg.clone());
                }
                self.emit_persistent_alert(
                    store,
                    &ev.scope_key,
                    ev.cycle.start_ms,
                    AlertKind::WarnWindow,
                    now_ms,
                    win.limit_usd,
                    msg,
                );
            }
        }
    }

    fn try_fire_session_warn(
        &self,
        session_key: &str,
        scope_key: &str,
        cycle_start_ms: i64,
        kind: AlertKind,
    ) -> bool {
        self.session_warn_latches
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert((
                session_key.to_string(),
                scope_key.to_string(),
                cycle_start_ms,
                kind,
            ))
    }

    pub fn notify_limit_updated(&self) {
        let ConfigLoadState::Active { config, .. } = self.config_store.load() else {
            return;
        };
        let Ok(store) = self.ledger() else {
            return;
        };
        let Ok(tz) = resolve_timezone(config.timezone.as_deref()) else {
            return;
        };
        let now_ms = self.clock.now_ms();

        let mut rules_to_check: Vec<(String, String, Option<&str>, &BudgetRule)> = Vec::new();
        if let Some(g) = &config.global {
            rules_to_check.push(("global".into(), "global".into(), None, g));
        }
        for (p, r) in &config.providers {
            rules_to_check.push((
                format!("provider:{p}"),
                format!("provider '{p}'"),
                Some(p.as_str()),
                r,
            ));
        }

        for (scope_key, scope_label, provider_filter, rule) in rules_to_check {
            if let Ok(ResolvedCycle::Active(cycle)) = resolve_rule_cycle(rule, tz, now_ms)
                && let Ok(ev) = self.evaluate_active_rule(
                    store.as_ref(),
                    &scope_key,
                    &scope_label,
                    provider_filter,
                    rule,
                    cycle,
                )
            {
                let warn_cycle_thresh = rule.limit_usd * config.warn_at;
                let _ = store.clear_alert_latches_below(
                    &scope_key,
                    ev.cycle.start_ms,
                    AlertKind::WarnCycle,
                    ev.cycle_spend,
                    warn_cycle_thresh,
                );
                let _ = store.clear_alert_latches_below(
                    &scope_key,
                    ev.cycle.start_ms,
                    AlertKind::BlockedCycle,
                    ev.cycle_spend,
                    rule.limit_usd,
                );
                if ev.cycle_spend < warn_cycle_thresh {
                    self.session_warn_latches
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .retain(|(_, s, c, k)| {
                            !(s == &scope_key
                                && *c == ev.cycle.start_ms
                                && *k == AlertKind::WarnCycle)
                        });
                }
                if let (Some(win), Some(w_spend)) = (&rule.window, ev.window_spend) {
                    let warn_win_thresh = win.limit_usd * config.warn_at;
                    let _ = store.clear_alert_latches_below(
                        &scope_key,
                        ev.cycle.start_ms,
                        AlertKind::WarnWindow,
                        w_spend,
                        warn_win_thresh,
                    );
                    let _ = store.clear_alert_latches_below(
                        &scope_key,
                        ev.cycle.start_ms,
                        AlertKind::BlockedWindow,
                        w_spend,
                        win.limit_usd,
                    );
                    if w_spend < warn_win_thresh {
                        self.session_warn_latches
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .retain(|(_, s, c, k)| {
                                !(s == &scope_key
                                    && *c == ev.cycle.start_ms
                                    && *k == AlertKind::WarnWindow)
                            });
                    }
                }
            }
        }
    }

    pub fn footer_status_text(&self, active_provider: Option<&str>) -> Option<String> {
        let config = match self.config_store.load() {
            ConfigLoadState::Inactive => return None,
            ConfigLoadState::FailedStartup(_) => return Some("[BLOCKED] budget error".into()),
            ConfigLoadState::Active { config, .. } => config,
        };
        let Ok(store) = self.ledger() else {
            return Some("[BLOCKED] budget ledger error".into());
        };
        let Ok(tz) = resolve_timezone(config.timezone.as_deref()) else {
            return Some("[BLOCKED] budget tz error".into());
        };
        let now_ms = self.clock.now_ms();

        // Pick rule to display: active provider rule if configured, else global, else first provider rule.
        let selected: Option<(String, String, Option<&str>, &BudgetRule)> = active_provider
            .filter(|p| !p.is_empty())
            .and_then(|p| {
                config
                    .providers
                    .get_key_value(p)
                    .map(|(k, r)| (format!("provider:{k}"), k.clone(), Some(k.as_str()), r))
            })
            .or_else(|| {
                config
                    .global
                    .as_ref()
                    .map(|r| ("global".into(), "global".into(), None, r))
            })
            .or_else(|| {
                config
                    .providers
                    .iter()
                    .next()
                    .map(|(k, r)| (format!("provider:{k}"), k.clone(), Some(k.as_str()), r))
            });

        let (scope_key, scope_label, provider_filter, rule) = selected?;
        match resolve_rule_cycle(rule, tz, now_ms).ok()? {
            ResolvedCycle::Scheduled { start_label, .. } => {
                Some(format!("budget starts {start_label}"))
            }
            ResolvedCycle::Expired { ended_label, .. } => {
                Some(format!("[BLOCKED] budget ended {ended_label}"))
            }
            ResolvedCycle::Active(cycle) => {
                let ev = self
                    .evaluate_active_rule(
                        store.as_ref(),
                        &scope_key,
                        &scope_label,
                        provider_filter,
                        rule,
                        cycle,
                    )
                    .ok()?;

                // Also check if global is breached/warning when displaying a provider rule.
                let mut max_ratio = ev.max_utilization();
                if provider_filter.is_some()
                    && let Some(g_rule) = &config.global
                    && !active_provider.is_some_and(|p| self.subscriptions.is_subscription(p))
                    && let Ok(ResolvedCycle::Active(g_cycle)) =
                        resolve_rule_cycle(g_rule, tz, now_ms)
                    && let Ok(g_ev) = self.evaluate_active_rule(
                        store.as_ref(),
                        "global",
                        "global",
                        None,
                        g_rule,
                        g_cycle,
                    )
                {
                    max_ratio = max_ratio.max(g_ev.max_utilization());
                }

                let prefix = if max_ratio >= 1.0 {
                    "[BLOCKED] "
                } else if max_ratio >= config.warn_at {
                    "[!] "
                } else {
                    ""
                };

                let body = match (&ev.rule.window, ev.window_spend) {
                    (Some(win), Some(w_spend)) => format!(
                        "budget {} ${:.1}/{} · ${:.1}/{}",
                        win.length,
                        w_spend,
                        format_limit_compact(win.limit_usd),
                        ev.cycle_spend,
                        format_limit_compact(ev.rule.limit_usd),
                    ),
                    _ => {
                        let days_left =
                            ((ev.cycle.end_exclusive_ms - now_ms).max(0) + 86_399_999) / 86_400_000;
                        format!(
                            "budget ${:.1}/{} ({days_left}d left)",
                            ev.cycle_spend,
                            format_limit_compact(ev.rule.limit_usd),
                        )
                    }
                };
                Some(format!("{prefix}{body}"))
            }
        }
    }

    pub fn sync_cycle_spend(
        &self,
        provider: Option<&str>,
        actual_usd: f64,
    ) -> Result<String, String> {
        if !actual_usd.is_finite() || actual_usd < 0.0 {
            return Err("sync amount must be a finite non-negative USD value".to_string());
        }
        let config = match self.config_store.load() {
            ConfigLoadState::Inactive => {
                return Err(
                    "budget is not active; configure a cycle first via /budget set <usd> --from YYYY-MM-DD --to YYYY-MM-DD"
                        .to_string(),
                );
            }
            ConfigLoadState::FailedStartup(err) => return Err(err),
            ConfigLoadState::Active { config, .. } => config,
        };
        let tz = resolve_timezone(config.timezone.as_deref())?;
        let now_ms = self.clock.now_ms();
        let (scope_key, scope_label, provider_filter, rule) = match provider {
            Some(p) => {
                let r = config
                    .providers
                    .get(p)
                    .ok_or_else(|| format!("no budget rule configured for provider '{p}'"))?;
                (
                    format!("provider:{p}"),
                    format!("provider '{p}'"),
                    Some(p),
                    r,
                )
            }
            None => {
                let r = config.global.as_ref().ok_or_else(|| {
                    "no global budget rule configured; pass --provider <id> or run /budget set first"
                        .to_string()
                })?;
                ("global".to_string(), "global".to_string(), None, r)
            }
        };
        let ResolvedCycle::Active(cycle) = resolve_rule_cycle(rule, tz, now_ms)? else {
            return Err(format!(
                "cannot sync {scope_label}: cycle is not currently active"
            ));
        };
        let store = self.ledger()?;
        let ev = self.evaluate_active_rule(
            store.as_ref(),
            &scope_key,
            &scope_label,
            provider_filter,
            rule,
            cycle,
        )?;
        let delta_usd = actual_usd - ev.cycle_spend;
        store.record_calibration(&CalibrationEntry {
            timestamp_ms: now_ms,
            scope_key,
            cycle_start_ms: ev.cycle.start_ms,
            delta_usd,
            note: Some("manual /budget sync".into()),
        })?;
        self.notify_limit_updated();
        Ok(format!(
            "Synced {scope_label} cycle ({} ~ {}) spend from ${:.2} to ${:.2} (delta {:+.2}).",
            ev.cycle.start_label, ev.cycle.end_label, ev.cycle_spend, actual_usd, delta_usd
        ))
    }

    pub fn status_report(&self) -> Result<String, String> {
        let (config, stale_warning) = match self.config_store.load() {
            ConfigLoadState::Inactive => {
                return Ok(
                    "Budget gate: inactive.\nConfigure with: /budget set <usd> --from YYYY-MM-DD --to YYYY-MM-DD [--window 7d:<usd>]"
                        .to_string(),
                );
            }
            ConfigLoadState::FailedStartup(err) => {
                return Err(format!("Budget gate BLOCKED (config error): {err}"));
            }
            ConfigLoadState::Active {
                config,
                stale_warning,
            } => (config, stale_warning),
        };
        let tz = resolve_timezone(config.timezone.as_deref())?;
        let store = self.ledger()?;
        let now_ms = self.clock.now_ms();

        let mut lines = Vec::new();
        if let Some(warn) = stale_warning {
            lines.push(format!("Warning: {warn}"));
        }
        lines.push(format!(
            "Budget gate: active (warnAt {:.0}%, unpricedModels {:?})",
            config.warn_at * 100.0,
            config.unpriced_models
        ));

        let mut active_bounds_for_breakdown: Option<(i64, i64)> = None;
        if let Some(rule) = &config.global {
            self.append_rule_report(
                store.as_ref(),
                "global",
                "Global (paid APIs)",
                None,
                rule,
                tz,
                now_ms,
                &mut active_bounds_for_breakdown,
                &mut lines,
            )?;
        }
        for (provider_id, rule) in &config.providers {
            self.append_rule_report(
                store.as_ref(),
                &format!("provider:{provider_id}"),
                &format!("Provider '{provider_id}'"),
                Some(provider_id.as_str()),
                rule,
                tz,
                now_ms,
                &mut active_bounds_for_breakdown,
                &mut lines,
            )?;
        }

        if let Some((b_start, b_end)) = active_bounds_for_breakdown {
            let items: Vec<ProviderOriginBreakdown> = store.breakdown(b_start, b_end)?;
            if !items.is_empty() {
                lines.push("Cycle breakdown:".to_string());
                for item in items {
                    let sub_tag = if item.is_subscription { " (sub)" } else { "" };
                    lines.push(format!(
                        "  - {} [{}]{sub_tag}: ${:.2} ({} calls)",
                        item.provider_id, item.origin, item.cost_usd, item.calls
                    ));
                }
            }
        }
        Ok(lines.join("\n"))
    }

    #[allow(clippy::too_many_arguments)]
    fn append_rule_report(
        &self,
        store: &dyn BudgetStore,
        scope_key: &str,
        heading: &str,
        provider_filter: Option<&str>,
        rule: &BudgetRule,
        tz: BudgetTimezone,
        now_ms: i64,
        breakdown_bounds: &mut Option<(i64, i64)>,
        lines: &mut Vec<String>,
    ) -> Result<(), String> {
        match resolve_rule_cycle(rule, tz, now_ms)? {
            ResolvedCycle::Scheduled { start_label, .. } => {
                lines.push(format!(
                    "- {heading}: scheduled (starts {start_label}), limit ${:.2}",
                    rule.limit_usd
                ));
            }
            ResolvedCycle::Expired { ended_label, .. } => {
                lines.push(format!(
                    "- {heading}: EXPIRED (ended {ended_label}, autoRenew=false) [BLOCKED]"
                ));
            }
            ResolvedCycle::Active(cycle) => {
                if breakdown_bounds.is_none() {
                    *breakdown_bounds = Some((cycle.start_ms, cycle.end_exclusive_ms));
                }
                let days_left =
                    ((cycle.end_exclusive_ms - now_ms).max(0) + 86_399_999) / 86_400_000;
                let ev = self.evaluate_active_rule(
                    store,
                    scope_key,
                    heading,
                    provider_filter,
                    rule,
                    cycle,
                )?;
                let c_pct = if rule.limit_usd > 0.0 {
                    (ev.cycle_spend / rule.limit_usd) * 100.0
                } else {
                    100.0
                };
                lines.push(format!(
                    "- {heading} ({} ~ {}, {days_left}d left): cycle ${:.2} / ${:.2} ({c_pct:.0}%)",
                    ev.cycle.start_label, ev.cycle.end_label, ev.cycle_spend, rule.limit_usd
                ));
                if let (Some(win), Some(w_spend)) = (&rule.window, ev.window_spend) {
                    let w_pct = if win.limit_usd > 0.0 {
                        (w_spend / win.limit_usd) * 100.0
                    } else {
                        100.0
                    };
                    lines.push(format!(
                        "  pacing window ({}): ${:.2} / ${:.2} ({w_pct:.0}%)",
                        win.length, w_spend, win.limit_usd
                    ));
                }
                lines.push(format!(
                    "  effective remaining: ${:.2}",
                    ev.effective_remaining()
                ));
            }
        }
        Ok(())
    }
}

fn format_limit_compact(usd: f64) -> String {
    if (usd - usd.round()).abs() < 1e-6 {
        format!("${:.0}", usd.round())
    } else {
        format!("${usd:.2}")
    }
}

fn model_has_pricing(cost: Option<&ModelCost>) -> bool {
    let Some(cost) = cost else {
        return false;
    };
    cost.input > 0.0
        || cost.output > 0.0
        || cost.cache_read > 0.0
        || cost.cache_write > 0.0
        || cost.image_output.unwrap_or(0.0) > 0.0
        || cost
            .tiers
            .iter()
            .any(|t| t.input > 0.0 || t.output > 0.0 || t.cache_read > 0.0 || t.cache_write > 0.0)
}

#[cfg(test)]
mod tests {
    use chrono::DateTime;
    use pi_core::UsageCost;

    use super::*;
    use crate::clock::ManualClock;
    use crate::config::{BudgetConfig, InMemoryBudgetConfigStore};
    use crate::store::InMemoryBudgetStore;
    use crate::subscription::StaticSubscriptionClassifier;

    fn ts(rfc3339: &str) -> i64 {
        DateTime::parse_from_rfc3339(rfc3339)
            .unwrap()
            .timestamp_millis()
    }

    fn usage_with_cost(tokens: u64, total_usd: f64, from_provider: Option<bool>) -> Usage {
        Usage {
            input: tokens,
            total_tokens: tokens,
            cost: UsageCost {
                total_from_provider: from_provider,
                total: total_usd,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn strictest_rule_wins_when_window_limit_exceeds_remaining_cycle_budget() {
        let cfg = BudgetConfig::from_json_str(
            r#"{
                "enabled": true,
                "timezone": "Asia/Shanghai",
                "global": {
                    "start": "2026-12-01",
                    "end": "2026-12-31",
                    "limitUsd": 200.0,
                    "window": { "length": "7d", "limitUsd": 90.0 }
                }
            }"#,
        )
        .unwrap();
        let clock = Arc::new(ManualClock::new(ts("2026-12-05T10:00:00+08:00")));
        let service = BudgetService::new(
            Arc::new(InMemoryBudgetConfigStore::new(Some(cfg))),
            Ok(Arc::new(InMemoryBudgetStore::new())),
            clock.clone(),
            Arc::new(StaticSubscriptionClassifier),
        );

        service.record_usage_and_evaluate(
            "s1",
            Some("r1"),
            "user",
            "openai",
            "gpt-5",
            &usage_with_cost(10_000, 170.0, Some(false)),
        );

        clock.set_ms(ts("2026-12-20T10:00:00+08:00"));
        service.record_usage_and_evaluate(
            "s1",
            Some("r2"),
            "user",
            "openai",
            "gpt-5",
            &usage_with_cost(1_000, 10.0, Some(false)),
        );

        let report = service.status_report().unwrap();
        assert!(
            report.contains("$20.00"),
            "report should show $20.00 effective remaining, got:\n{report}"
        );

        service.record_usage_and_evaluate(
            "s1",
            Some("r3"),
            "user",
            "openai",
            "gpt-5",
            &usage_with_cost(2_000, 20.50, Some(false)),
        );
        let err = service
            .check_pre_flight(&BudgetCheckRequest {
                provider_id: "openai".into(),
                model_id: "gpt-5".into(),
                model_cost: Some(ModelCost {
                    input: 1.0,
                    ..Default::default()
                }),
            })
            .unwrap_err();
        assert!(
            err.reason.contains("Budget limit reached"),
            "{}",
            err.reason
        );
        assert!(err.reason.contains("200.00"), "{}", err.reason);
    }

    #[test]
    fn unpriced_models_warn_once_per_session_and_block_mode_rejects_zero_or_unlisted_models() {
        let cfg = BudgetConfig::from_json_str(
            r#"{
                "enabled": true,
                "timezone": "Asia/Shanghai",
                "unpricedModels": "warn",
                "global": { "start": "2026-12-01", "end": "2026-12-31", "limitUsd": 200.0 }
            }"#,
        )
        .unwrap();
        let cfg_store = Arc::new(InMemoryBudgetConfigStore::new(Some(cfg)));
        let clock = Arc::new(ManualClock::new(ts("2026-12-10T10:00:00+08:00")));
        let service = BudgetService::new(
            cfg_store.clone(),
            Ok(Arc::new(InMemoryBudgetStore::new())),
            clock,
            Arc::new(StaticSubscriptionClassifier),
        );

        let first = service.record_usage_and_evaluate(
            "sess-1",
            Some("r1"),
            "user",
            "custom-gw",
            "qwen",
            &usage_with_cost(500, 0.0, Some(false)),
        );
        assert_eq!(first.warnings.len(), 1);
        assert!(first.warnings[0].contains("custom-gw/qwen"));

        let second = service.record_usage_and_evaluate(
            "sess-1",
            Some("r2"),
            "user",
            "custom-gw",
            "qwen",
            &usage_with_cost(500, 0.0, Some(false)),
        );
        assert!(second.warnings.is_empty());

        let free_provider = service.record_usage_and_evaluate(
            "sess-2",
            Some("r3"),
            "user",
            "openrouter",
            "free-tier",
            &usage_with_cost(500, 0.0, Some(true)),
        );
        assert!(free_provider.warnings.is_empty());

        cfg_store
            .update(&mut |c| {
                c.unpriced_models = crate::config::UnpricedPolicy::Block;
                Ok(())
            })
            .unwrap();
        assert!(
            service
                .check_pre_flight(&BudgetCheckRequest {
                    provider_id: "custom-gw".into(),
                    model_id: "unlisted".into(),
                    model_cost: None,
                })
                .is_err()
        );
        assert!(
            service
                .check_pre_flight(&BudgetCheckRequest {
                    provider_id: "custom-gw".into(),
                    model_id: "zero-rate".into(),
                    model_cost: Some(ModelCost::default()),
                })
                .is_err()
        );
    }

    #[test]
    fn external_config_limit_increase_rearms_alert_latch_and_second_expired_cycle_alerts() {
        let now = ts("2026-12-20T10:00:00+08:00");
        let clock = Arc::new(ManualClock::new(now));
        let initial_cfg = BudgetConfig::from_json_str(
            r#"{
                "enabled": true,
                "timezone": "Asia/Shanghai",
                "global": {
                    "start": "2026-12-01",
                    "end": "2026-12-31",
                    "limitUsd": 200.0,
                    "window": { "length": "7d", "limitUsd": 30.0 }
                }
            }"#,
        )
        .unwrap();
        let cfg_store = Arc::new(InMemoryBudgetConfigStore::new(Some(initial_cfg)));
        let alerts: Arc<Mutex<Vec<BudgetAlert>>> = Arc::new(Mutex::new(Vec::new()));
        let alerts_sink = Arc::clone(&alerts);
        let service = BudgetService::new(
            cfg_store.clone(),
            Ok(Arc::new(InMemoryBudgetStore::new())),
            clock.clone(),
            Arc::new(StaticSubscriptionClassifier),
        )
        .with_alert_sink(Arc::new(move |a| alerts_sink.lock().unwrap().push(a)));

        // 1. Spend $31 -> fires 1st BlockedWindow alert at $30 limit.
        let _ = service.record_usage_and_evaluate(
            "s1",
            Some("r1"),
            "daemon",
            "openai",
            "gpt-5",
            &usage_with_cost(1_000, 31.0, Some(true)),
        );
        assert_eq!(
            alerts
                .lock()
                .unwrap()
                .iter()
                .filter(|a| a.kind == AlertKind::BlockedWindow)
                .count(),
            1
        );

        // 2. Simulate external `budget.json` edit raising window limit from $30 to $90 WITHOUT calling `notify_limit_updated()`.
        cfg_store
            .update(&mut |c| {
                c.global
                    .as_mut()
                    .unwrap()
                    .window
                    .as_mut()
                    .unwrap()
                    .limit_usd = 90.0;
                Ok(())
            })
            .unwrap();

        // 3. Spend another $60 ($91 total >= $90) -> must fire a 2nd BlockedWindow alert for the raised $90 cap!
        let _ = service.record_usage_and_evaluate(
            "s1",
            Some("r2"),
            "daemon",
            "openai",
            "gpt-5",
            &usage_with_cost(1_000, 60.0, Some(true)),
        );
        assert_eq!(
            alerts
                .lock()
                .unwrap()
                .iter()
                .filter(|a| a.kind == AlertKind::BlockedWindow)
                .count(),
            2
        );

        // 4. Two distinct non-renewing expired cycles must each emit an Expired alert.
        cfg_store
            .update(&mut |c| {
                c.global = Some(BudgetRule {
                    start: "2026-11-01".into(),
                    end: "2026-11-30".into(),
                    auto_renew: false,
                    limit_usd: 100.0,
                    window: None,
                });
                Ok(())
            })
            .unwrap();
        let req = BudgetCheckRequest {
            provider_id: "openai".into(),
            model_id: "gpt-5".into(),
            model_cost: None,
        };
        assert!(service.check_pre_flight(&req).is_err());
        assert_eq!(
            alerts
                .lock()
                .unwrap()
                .iter()
                .filter(|a| a.kind == AlertKind::Expired)
                .count(),
            1
        );

        cfg_store
            .update(&mut |c| {
                c.global = Some(BudgetRule {
                    start: "2026-12-01".into(),
                    end: "2026-12-15".into(),
                    auto_renew: false,
                    limit_usd: 100.0,
                    window: None,
                });
                Ok(())
            })
            .unwrap();
        assert!(service.check_pre_flight(&req).is_err());
        assert_eq!(
            alerts
                .lock()
                .unwrap()
                .iter()
                .filter(|a| a.kind == AlertKind::Expired)
                .count(),
            2
        );
    }
}
