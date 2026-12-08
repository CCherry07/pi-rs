//! Generation-local runtime state maintained directly by [`crate::StarlinePlugin`]'s
//! `Plugin` lifecycle hooks (zero Ratatui dependencies).

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

#[cfg(feature = "ratatui")]
use pi_core::ContextBudget;
use pi_core::{Message, ModelSpec, ThinkingLevel, Usage};
use pi_plugin::{ContextUsage, ModelsContext, SessionContext};
use serde_json::Value;
use serde_json::value::RawValue;

#[cfg(feature = "ratatui")]
use crate::context_breakdown::{
    LiveContextInputs, StarlineContextBreakdown, breakdown_from_budget, breakdown_from_live,
};
use crate::probes::ProbeManager;

const MAX_TPS_SAMPLES: usize = 32;
#[cfg(feature = "ratatui")]
const MAX_UNSCOPED_MODELS: usize = 8;
const WORKSPACE_PRESET_METADATA_KEY: &str = "pi-rs.workspace-preset";

/// One selectable model row in Starline's floating Model picker popover.
#[cfg(feature = "ratatui")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ModelPickerChoice {
    pub(crate) provider: String,
    pub(crate) id: String,
    pub(crate) thinking_level: Option<ThinkingLevel>,
    pub(crate) current: bool,
}

/// Model choices shown in the Model pill popover (`scoped` first, else `available` capped at 8).
#[cfg(feature = "ratatui")]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ModelPickerChoices {
    pub(crate) choices: Vec<ModelPickerChoice>,
    pub(crate) more: usize,
}

/// Thinking levels supported by the active model for the Thinking pill popover.
#[cfg(feature = "ratatui")]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ThinkingPickerChoices {
    pub(crate) levels: Vec<ThinkingLevel>,
    pub(crate) current: Option<ThinkingLevel>,
    pub(crate) reasoning_supported: bool,
}

#[cfg(all(test, feature = "ratatui"))]
#[derive(Debug, Clone, Default)]
pub(crate) struct TestLiveContext {
    pub(crate) system_prompt: String,
    pub(crate) all_tools: Vec<pi_core::ToolSpec>,
    pub(crate) active_tools: Vec<String>,
    pub(crate) context_entries: Vec<Arc<RawValue>>,
    pub(crate) reserve_tokens: u64,
}

/// Throughput sample captured at the end of an assistant turn.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TpsSample {
    pub timestamp_ms: i64,
    pub output_tokens: u64,
    pub duration_ms: u64,
    pub tps: f64,
    pub context_pct: Option<f64>,
}

/// Immutable snapshot of session/model/usage/throughput state tracked by `StarlinePlugin`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StarlineSessionSnapshot {
    pub provider: String,
    pub model: String,
    pub context_window: Option<u64>,
    pub thinking: String,
    pub session_name: Option<String>,
    pub workspace_preset: Option<String>,
    pub usage: Usage,
    pub latest_cache_hit_rate: Option<f64>,
    pub context_tokens: Option<u64>,
    pub is_compacting: bool,
    pub working_started_at_ms: Option<i64>,
    pub last_turn_duration_ms: Option<u64>,
    pub last_tps: Option<f64>,
    pub tps_samples: Vec<TpsSample>,
}

impl StarlineSessionSnapshot {
    pub fn average_tps(&self) -> Option<f64> {
        if self.tps_samples.is_empty() {
            return self.last_tps;
        }
        let sum: f64 = self.tps_samples.iter().map(|s| s.tps).sum();
        Some(sum / self.tps_samples.len() as f64)
    }

    pub fn context_pct(&self) -> Option<f64> {
        let tokens = self.context_tokens?;
        let window = self.context_window.filter(|&w| w > 0)?;
        Some((tokens as f64 / window as f64) * 100.0)
    }
}

/// Thread-safe state shared between [`crate::StarlinePlugin`]'s `Plugin` hooks and TUI widgets.
pub(crate) struct StarlineRuntimeState {
    session_ctx: RwLock<Option<SessionContext>>,
    models_ctx: RwLock<Option<ModelsContext>>,
    snapshot: RwLock<StarlineSessionSnapshot>,
    turn_output_tokens: RwLock<u64>,
    #[cfg(feature = "ratatui")]
    fast_git_branch: RwLock<(String, Option<String>)>,
    probes: Arc<ProbeManager>,
    revision: AtomicU64,
    #[cfg(all(test, feature = "ratatui"))]
    test_context_budget: RwLock<Option<ContextBudget>>,
    #[cfg(all(test, feature = "ratatui"))]
    test_live_context: RwLock<Option<TestLiveContext>>,
    #[cfg(all(test, feature = "ratatui"))]
    test_pending_messages: RwLock<(Vec<String>, Vec<String>)>,
    #[cfg(all(test, feature = "ratatui"))]
    test_model_choices: RwLock<Option<ModelPickerChoices>>,
    #[cfg(all(test, feature = "ratatui"))]
    test_thinking_choices: RwLock<Option<ThinkingPickerChoices>>,
}

impl StarlineRuntimeState {
    pub(crate) fn new() -> Self {
        Self {
            session_ctx: RwLock::new(None),
            models_ctx: RwLock::new(None),
            snapshot: RwLock::new(StarlineSessionSnapshot::default()),
            turn_output_tokens: RwLock::new(0),
            #[cfg(feature = "ratatui")]
            fast_git_branch: RwLock::new((String::new(), None)),
            probes: ProbeManager::new(),
            revision: AtomicU64::new(1),
            #[cfg(all(test, feature = "ratatui"))]
            test_context_budget: RwLock::new(None),
            #[cfg(all(test, feature = "ratatui"))]
            test_live_context: RwLock::new(None),
            #[cfg(all(test, feature = "ratatui"))]
            test_pending_messages: RwLock::new((Vec::new(), Vec::new())),
            #[cfg(all(test, feature = "ratatui"))]
            test_model_choices: RwLock::new(None),
            #[cfg(all(test, feature = "ratatui"))]
            test_thinking_choices: RwLock::new(None),
        }
    }

    #[cfg(feature = "ratatui")]
    pub(crate) fn probes(&self) -> &Arc<ProbeManager> {
        &self.probes
    }

    #[allow(dead_code)]
    pub(crate) fn revision(&self) -> u64 {
        self.revision
            .load(Ordering::Relaxed)
            .wrapping_add(self.probes.revision())
    }

    fn bump(&self) {
        self.revision.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn snapshot(&self) -> StarlineSessionSnapshot {
        self.snapshot
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Reads live `(steering, follow_up)` queued messages directly from the bound `SessionContext`.
    #[cfg(feature = "ratatui")]
    pub(crate) fn pending_messages(&self) -> (Vec<String>, Vec<String>) {
        if let Some(ctx) = self
            .session_ctx
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            && let Ok(pair) = ctx.pending_messages()
        {
            return pair;
        }
        #[cfg(test)]
        {
            return self
                .test_pending_messages
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
        }
        #[cfg(not(test))]
        (Vec::new(), Vec::new())
    }

    /// Reads the latest `ContextBudget` breakdown directly from the bound `SessionContext`.
    #[cfg(feature = "ratatui")]
    pub(crate) fn context_budget(&self) -> Option<ContextBudget> {
        if let Some(ctx) = self
            .session_ctx
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            && let Ok(budget) = ctx.context_budget()
        {
            return budget;
        }
        #[cfg(test)]
        {
            return self
                .test_context_budget
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
        }
        #[cfg(not(test))]
        None
    }

    /// Computes a complete per-module context breakdown for the Context pill & popover.
    ///
    /// Uses Pi's latest request-time `ContextBudget` when present (reconciled against measured
    /// provider tokens), and falls back to live estimation from `SessionContext` (`system_prompt`,
    /// active tool schemas, `context_entries`) so the breakdown is available even before turn 1,
    /// after `/resume`, `/reload`, or compaction.
    #[cfg(feature = "ratatui")]
    pub(crate) fn context_breakdown(&self) -> Option<StarlineContextBreakdown> {
        let snap = self.snapshot();
        let session_opt = self
            .session_ctx
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let models_opt = self
            .models_ctx
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();

        let live_usage = session_opt
            .as_ref()
            .and_then(|ctx| ctx.context_usage().ok().flatten());
        let measured_tokens = live_usage
            .as_ref()
            .and_then(|cu| cu.tokens)
            .filter(|&t| t > 0)
            .or_else(|| snap.context_tokens.filter(|&t| t > 0));
        let fallback_window = live_usage
            .as_ref()
            .map(|cu| cu.context_window)
            .filter(|&w| w > 0)
            .or_else(|| snap.context_window.filter(|&w| w > 0))
            .or_else(|| {
                models_opt
                    .as_ref()
                    .and_then(|m| m.current().ok().flatten())
                    .map(|m| m.context_window)
                    .filter(|&w| w > 0)
            });

        if let Some(budget) = self.context_budget() {
            return Some(breakdown_from_budget(
                &budget,
                measured_tokens,
                fallback_window,
            ));
        }

        if let Some(ctx) = session_opt {
            let system_prompt = ctx.system_prompt().unwrap_or_default();
            let all_tools = ctx.tools().unwrap_or_default();
            let active_tools = ctx.active_tools().unwrap_or_default();
            let context_entries = ctx.context_entries().unwrap_or_default();
            let breakdown = breakdown_from_live(LiveContextInputs {
                system_prompt: &system_prompt,
                all_tools: &all_tools,
                active_tools: &active_tools,
                context_entries: &context_entries,
                measured_tokens,
                context_window: fallback_window,
                reserve_tokens: 0,
            });
            if breakdown.total > 0 || breakdown.context_window.is_some() {
                return Some(breakdown);
            }
        }

        #[cfg(test)]
        if let Some(live) = self
            .test_live_context
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
        {
            return Some(breakdown_from_live(LiveContextInputs {
                system_prompt: &live.system_prompt,
                all_tools: &live.all_tools,
                active_tools: &live.active_tools,
                context_entries: &live.context_entries,
                measured_tokens,
                context_window: fallback_window,
                reserve_tokens: live.reserve_tokens,
            }));
        }

        if measured_tokens.is_some() || fallback_window.is_some() {
            return Some(breakdown_from_live(LiveContextInputs {
                system_prompt: "",
                all_tools: &[],
                active_tools: &[],
                context_entries: &[],
                measured_tokens,
                context_window: fallback_window,
                reserve_tokens: 0,
            }));
        }

        None
    }

    /// Reads the selectable model choices for the Model pill popover (`scoped` first, else
    /// `available` capped at 8 with `more` overflow count, always including the active model).
    #[cfg(feature = "ratatui")]
    pub(crate) fn model_choices(&self) -> ModelPickerChoices {
        #[cfg(test)]
        if let Some(overridden) = self
            .test_model_choices
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
        {
            return overridden;
        }

        let snap = self.snapshot();
        let models_opt = self
            .models_ctx
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();

        if let Some(models) = models_opt {
            let current_pair = models
                .current()
                .ok()
                .flatten()
                .map(|m| (m.provider.to_string(), m.id.to_string()))
                .or_else(|| {
                    models
                        .selection()
                        .ok()
                        .flatten()
                        .map(|s| (s.provider.to_string(), s.model_id.to_string()))
                })
                .or_else(|| {
                    (!snap.provider.is_empty() && !snap.model.is_empty())
                        .then(|| (snap.provider.clone(), snap.model.clone()))
                });

            let is_current = |provider: &str, id: &str| {
                current_pair
                    .as_ref()
                    .is_some_and(|(cp, cid)| cp == provider && cid == id)
            };

            let scoped = models.scoped().unwrap_or_default();
            if !scoped.is_empty() {
                let choices = scoped
                    .into_iter()
                    .map(|entry| {
                        let provider = entry.model.provider.to_string();
                        let id = entry.model.id.to_string();
                        let current = is_current(&provider, &id);
                        ModelPickerChoice {
                            provider,
                            id,
                            thinking_level: entry.thinking_level,
                            current,
                        }
                    })
                    .collect();
                return ModelPickerChoices { choices, more: 0 };
            }

            let available = models.available().unwrap_or_default();
            let mut choices: Vec<ModelPickerChoice> = available
                .iter()
                .take(MAX_UNSCOPED_MODELS)
                .map(|m| {
                    let provider = m.provider.to_string();
                    let id = m.id.to_string();
                    let current = is_current(&provider, &id);
                    ModelPickerChoice {
                        provider,
                        id,
                        thinking_level: None,
                        current,
                    }
                })
                .collect();
            let more = available.len().saturating_sub(choices.len());
            if let Some((cp, cid)) = current_pair
                && !choices.iter().any(|c| c.provider == cp && c.id == cid)
            {
                choices.insert(
                    0,
                    ModelPickerChoice {
                        provider: cp,
                        id: cid,
                        thinking_level: None,
                        current: true,
                    },
                );
            }
            return ModelPickerChoices { choices, more };
        }

        if !snap.provider.is_empty() && !snap.model.is_empty() {
            return ModelPickerChoices {
                choices: vec![ModelPickerChoice {
                    provider: snap.provider,
                    id: snap.model,
                    thinking_level: None,
                    current: true,
                }],
                more: 0,
            };
        }

        ModelPickerChoices::default()
    }

    /// Reads the thinking levels supported by the active model for the Thinking pill popover.
    #[cfg(feature = "ratatui")]
    pub(crate) fn thinking_choices(&self) -> ThinkingPickerChoices {
        #[cfg(test)]
        if let Some(overridden) = self
            .test_thinking_choices
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
        {
            return overridden;
        }

        let snap = self.snapshot();
        let models_opt = self
            .models_ctx
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();

        if let Some(models) = models_opt {
            let current = models
                .thinking_level()
                .ok()
                .flatten()
                .or_else(|| snap.thinking.trim().parse::<ThinkingLevel>().ok());
            if let Some(model) = models.current().ok().flatten() {
                if !model.reasoning {
                    return ThinkingPickerChoices {
                        levels: Vec::new(),
                        current,
                        reasoning_supported: false,
                    };
                }
                return ThinkingPickerChoices {
                    levels: model.supported_thinking_levels(),
                    current,
                    reasoning_supported: true,
                };
            }
            if let Some(current) = current {
                return ThinkingPickerChoices {
                    levels: default_thinking_levels(),
                    current: Some(current),
                    reasoning_supported: true,
                };
            }
        }

        if let Ok(current) = snap.thinking.trim().parse::<ThinkingLevel>() {
            return ThinkingPickerChoices {
                levels: default_thinking_levels(),
                current: Some(current),
                reasoning_supported: true,
            };
        }

        ThinkingPickerChoices::default()
    }

    /// Fast, non-blocking `.git/HEAD` branch lookup cached per `cwd` for instant first-frame display
    /// before the async `git status` probe completes.
    #[cfg(feature = "ratatui")]
    pub(crate) fn fast_git_branch(&self, cwd: &str) -> Option<String> {
        if cwd.trim().is_empty() {
            return None;
        }
        {
            let guard = self
                .fast_git_branch
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if guard.0 == cwd {
                return guard.1.clone();
            }
        }
        let branch = read_fast_git_branch(Path::new(cwd));
        let mut guard = self
            .fast_git_branch
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = (cwd.to_string(), branch.clone());
        branch
    }

    pub(crate) fn on_session_start(
        &self,
        session: SessionContext,
        models: ModelsContext,
        git_probe_enabled: bool,
        runtime_probe_enabled: bool,
    ) {
        let model = models.current().ok().flatten();
        let thinking = models.thinking_level().ok().flatten();
        let session_name = session.name().ok().flatten();
        let header = session.header().ok();
        let context_usage = session.context_usage().ok().flatten();
        let entries = session.entries().unwrap_or_default();
        let cwd = session
            .directory()
            .ok()
            .map(|p| p.display().to_string())
            .unwrap_or_default();

        *self
            .session_ctx
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(session);
        *self
            .models_ctx
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(models);

        let (usage, latest_cache_hit_rate) = aggregate_entries_usage(&entries);
        let workspace_preset = header
            .as_deref()
            .and_then(parse_workspace_preset_from_header);

        {
            let mut snap = self
                .snapshot
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(m) = model {
                snap.provider = m.provider.to_string();
                snap.model = m.id.to_string();
                snap.context_window = Some(m.context_window);
            }
            if let Some(level) = thinking {
                snap.thinking = level.as_str().to_string();
            }
            snap.session_name = session_name;
            snap.workspace_preset = workspace_preset;
            snap.usage = usage;
            snap.latest_cache_hit_rate = latest_cache_hit_rate;
            if let Some(cu) = context_usage {
                snap.context_tokens = cu.tokens;
                if cu.context_window > 0 {
                    snap.context_window = Some(cu.context_window);
                }
            } else {
                snap.context_tokens = None;
            }
            snap.is_compacting = false;
            snap.working_started_at_ms = None;
        }
        *self
            .turn_output_tokens
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = 0;

        if !cwd.is_empty() {
            if git_probe_enabled {
                self.probes.maybe_refresh_git(&cwd, true);
            }
            if runtime_probe_enabled {
                self.probes.maybe_refresh_runtime(&cwd);
            }
        }
        self.bump();
    }

    pub(crate) fn on_model_select(&self, model: &ModelSpec, thinking: Option<ThinkingLevel>) {
        {
            let mut snap = self
                .snapshot
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            snap.provider = model.provider.to_string();
            snap.model = model.id.to_string();
            snap.context_window = Some(model.context_window);
            if let Some(level) = thinking {
                snap.thinking = level.as_str().to_string();
            }
        }
        self.bump();
    }

    pub(crate) fn on_thinking_select(&self, level: ThinkingLevel) {
        self.snapshot
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .thinking = level.as_str().to_string();
        self.bump();
    }

    pub(crate) fn on_session_info_changed(&self, name: Option<String>) {
        self.snapshot
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .session_name = name;
        self.bump();
    }

    pub(crate) fn on_compaction_start(&self) {
        self.snapshot
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_compacting = true;
        self.bump();
    }

    pub(crate) fn on_compaction_end(&self, context_usage: Option<ContextUsage>) {
        {
            let mut snap = self
                .snapshot
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            snap.is_compacting = false;
            snap.context_tokens = context_usage.and_then(|cu| cu.tokens);
        }
        self.bump();
    }

    pub(crate) fn on_compaction_failed(&self) {
        self.snapshot
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_compacting = false;
        self.bump();
    }

    pub(crate) fn on_session_tree(&self, session: &SessionContext) {
        let context_usage = session.context_usage().ok().flatten();
        let entries = session.entries().unwrap_or_default();
        let (usage, latest_cache_hit_rate) = aggregate_entries_usage(&entries);
        {
            let mut snap = self
                .snapshot
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            snap.usage = usage;
            snap.latest_cache_hit_rate = latest_cache_hit_rate;
            if let Some(cu) = context_usage {
                snap.context_tokens = cu.tokens;
                if cu.context_window > 0 {
                    snap.context_window = Some(cu.context_window);
                }
            } else {
                snap.context_tokens = None;
            }
        }
        self.bump();
    }

    pub(crate) fn on_session_shutdown(&self) {
        *self
            .session_ctx
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        *self
            .models_ctx
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        self.bump();
    }

    pub(crate) fn on_agent_start(&self, now_ms: i64) {
        self.snapshot
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .working_started_at_ms = Some(now_ms);
        *self
            .turn_output_tokens
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = 0;
        self.bump();
    }

    pub(crate) fn on_message_end(
        &self,
        message: &Message,
        context_usage: Option<ContextUsage>,
        now_ms: i64,
    ) {
        let Message::Assistant(assistant) = message else {
            return;
        };
        let mut turn_out = self
            .turn_output_tokens
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *turn_out = turn_out.saturating_add(assistant.usage.output);
        let turn_tokens = *turn_out;
        drop(turn_out);

        {
            let mut snap = self
                .snapshot
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            add_usage_inplace(&mut snap.usage, &assistant.usage);
            if let Some(rate) = cache_hit_rate(&assistant.usage) {
                snap.latest_cache_hit_rate = Some(rate);
            }
            if let Some(cu) = context_usage {
                snap.context_tokens = cu.tokens;
                if cu.context_window > 0 {
                    snap.context_window = Some(cu.context_window);
                }
            }
            if let Some(start) = snap.working_started_at_ms
                && turn_tokens > 0
            {
                let elapsed_ms = now_ms.saturating_sub(start).max(1) as u64;
                snap.last_tps = Some(turn_tokens as f64 / (elapsed_ms as f64 / 1000.0));
            }
        }
        self.bump();
    }

    pub(crate) fn on_tool_execution_end(&self, cwd: Option<&str>, git_probe_enabled: bool) {
        if git_probe_enabled && let Some(cwd) = cwd.filter(|c| !c.trim().is_empty()) {
            self.probes.maybe_refresh_git(cwd, false);
        }
    }

    pub(crate) fn on_agent_settled(
        &self,
        context_usage: Option<ContextUsage>,
        now_ms: i64,
        cwd: Option<&str>,
        git_probe_enabled: bool,
    ) {
        let turn_tokens = std::mem::take(
            &mut *self
                .turn_output_tokens
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        {
            let mut snap = self
                .snapshot
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(cu) = context_usage {
                snap.context_tokens = cu.tokens;
                if cu.context_window > 0 {
                    snap.context_window = Some(cu.context_window);
                }
            }
            if let Some(start) = snap.working_started_at_ms.take() {
                let duration_ms = now_ms.saturating_sub(start).max(1) as u64;
                snap.last_turn_duration_ms = Some(duration_ms);
                if turn_tokens > 0 {
                    let tps = turn_tokens as f64 / (duration_ms as f64 / 1000.0);
                    let context_pct = snap.context_pct();
                    snap.last_tps = Some(tps);
                    snap.tps_samples.push(TpsSample {
                        timestamp_ms: now_ms,
                        output_tokens: turn_tokens,
                        duration_ms,
                        tps,
                        context_pct,
                    });
                    if snap.tps_samples.len() > MAX_TPS_SAMPLES {
                        let overflow = snap.tps_samples.len() - MAX_TPS_SAMPLES;
                        snap.tps_samples.drain(0..overflow);
                    }
                }
            }
        }
        if git_probe_enabled && let Some(cwd) = cwd.filter(|c| !c.trim().is_empty()) {
            self.probes.maybe_refresh_git(cwd, false);
        }
        self.bump();
    }

    #[cfg(feature = "ratatui")]
    pub(crate) fn reset_turn_history(&self) {
        {
            let mut snap = self
                .snapshot
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            snap.working_started_at_ms = None;
            snap.last_turn_duration_ms = None;
            snap.last_tps = None;
            snap.tps_samples.clear();
        }
        *self
            .turn_output_tokens
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = 0;
        self.bump();
    }

    #[cfg(feature = "ratatui")]
    pub(crate) fn tree_choices(&self) -> TreePickerSnapshot {
        let session = self
            .session_ctx
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let Some(session) = session else {
            return TreePickerSnapshot::default();
        };
        let Ok(snapshot) = session.snapshot() else {
            return TreePickerSnapshot::default();
        };
        let entries = snapshot.entries();
        if entries.is_empty() {
            return TreePickerSnapshot::default();
        }
        let leaf_id = snapshot.leaf_id();
        let labels = snapshot.labels();

        let mut children: std::collections::HashMap<Option<&str>, Vec<usize>> =
            std::collections::HashMap::new();
        for (idx, entry) in entries.iter().enumerate() {
            children.entry(entry.parent_id()).or_default().push(idx);
        }

        let mut all_choices = Vec::new();
        let mut stack: Vec<(usize, usize)> = Vec::new();
        if let Some(roots) = children.get(&None) {
            for &idx in roots.iter().rev() {
                stack.push((idx, 0));
            }
        }

        while let Some((idx, depth)) = stack.pop() {
            let entry = &entries[idx];
            if let Some(kids) = children.get(&Some(entry.id())) {
                for &child_idx in kids.iter().rev() {
                    stack.push((child_idx, depth + 1));
                }
            }

            let is_current = leaf_id == Some(entry.id());
            let entry_label = labels.get(entry.id()).cloned();
            let parsed = serde_json::from_str::<serde_json::Value>(entry.raw().get()).ok();
            let (role, preview) = extract_tree_entry_preview(parsed.as_ref());

            if role.is_none() && entry_label.is_none() && !is_current {
                continue;
            }
            all_choices.push(TreePickerChoice {
                id: entry.id().to_string(),
                preview: preview.unwrap_or_else(|| entry.id().to_string()),
                role: role.unwrap_or("entry"),
                label: entry_label,
                depth,
                current: is_current,
            });
        }

        TreePickerSnapshot {
            choices: all_choices,
            more: 0,
        }
    }

    #[cfg(all(test, feature = "ratatui"))]
    pub(crate) fn set_snapshot_for_test(&self, snap: StarlineSessionSnapshot) {
        *self
            .snapshot
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = snap;
        self.bump();
    }

    #[cfg(all(test, feature = "ratatui"))]
    pub(crate) fn set_context_budget_for_test(&self, budget: Option<ContextBudget>) {
        *self
            .test_context_budget
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = budget;
    }

    #[cfg(all(test, feature = "ratatui"))]
    pub(crate) fn set_pending_messages_for_test(
        &self,
        steering: Vec<String>,
        follow_up: Vec<String>,
    ) {
        *self
            .test_pending_messages
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = (steering, follow_up);
    }

    #[cfg(all(test, feature = "ratatui"))]
    pub(crate) fn set_live_context_for_test(&self, live: Option<TestLiveContext>) {
        *self
            .test_live_context
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = live;
    }

    #[cfg(all(test, feature = "ratatui"))]
    pub(crate) fn set_model_choices_for_test(&self, choices: Option<ModelPickerChoices>) {
        *self
            .test_model_choices
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = choices;
    }

    #[cfg(all(test, feature = "ratatui"))]
    pub(crate) fn set_thinking_choices_for_test(&self, choices: Option<ThinkingPickerChoices>) {
        *self
            .test_thinking_choices
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = choices;
    }
}

#[cfg(feature = "ratatui")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TreePickerChoice {
    pub(crate) id: String,
    pub(crate) preview: String,
    pub(crate) role: &'static str,
    pub(crate) label: Option<String>,
    pub(crate) depth: usize,
    pub(crate) current: bool,
}

#[cfg(feature = "ratatui")]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct TreePickerSnapshot {
    pub(crate) choices: Vec<TreePickerChoice>,
    pub(crate) more: usize,
}

#[cfg(feature = "ratatui")]
fn extract_tree_entry_preview(
    raw: Option<&serde_json::Value>,
) -> (Option<&'static str>, Option<String>) {
    let Some(obj) = raw.and_then(serde_json::Value::as_object) else {
        return (None, None);
    };
    if obj.get("type").and_then(serde_json::Value::as_str) != Some("message") {
        return (None, None);
    }
    let Some(msg) = obj.get("message").and_then(serde_json::Value::as_object) else {
        return (None, None);
    };
    let role = match msg.get("role").and_then(serde_json::Value::as_str) {
        Some("user") => "user",
        Some("assistant") => "asst",
        _ => return (None, None),
    };
    let text = match msg.get("content") {
        Some(serde_json::Value::String(s)) => Some(s.as_str()),
        Some(serde_json::Value::Array(blocks)) => blocks.iter().find_map(|block| {
            let block_obj = block.as_object()?;
            if block_obj.get("type").and_then(serde_json::Value::as_str) == Some("text") {
                block_obj.get("text").and_then(serde_json::Value::as_str)
            } else {
                None
            }
        }),
        _ => None,
    };
    let preview = text.and_then(|s| {
        let first_line = s
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .unwrap_or("");
        (!first_line.is_empty()).then(|| first_line.to_string())
    });
    (Some(role), preview)
}

#[cfg(feature = "ratatui")]
fn default_thinking_levels() -> Vec<ThinkingLevel> {
    vec![
        ThinkingLevel::Off,
        ThinkingLevel::Minimal,
        ThinkingLevel::Low,
        ThinkingLevel::Medium,
        ThinkingLevel::High,
    ]
}

pub(crate) fn now_epoch_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn cache_hit_rate(usage: &Usage) -> Option<f64> {
    let prompt_tokens = usage.input + usage.cache_read + usage.cache_write;
    (prompt_tokens > 0).then(|| (usage.cache_read as f64 / prompt_tokens as f64) * 100.0)
}

fn add_opt_u64(acc: &mut Option<u64>, delta: Option<u64>) {
    if let Some(d) = delta {
        *acc = Some(acc.unwrap_or(0).saturating_add(d));
    }
}

fn add_usage_inplace(acc: &mut Usage, delta: &Usage) {
    acc.input = acc.input.saturating_add(delta.input);
    acc.output = acc.output.saturating_add(delta.output);
    acc.cache_read = acc.cache_read.saturating_add(delta.cache_read);
    acc.cache_write = acc.cache_write.saturating_add(delta.cache_write);
    add_opt_u64(&mut acc.cache_write_1h, delta.cache_write_1h);
    add_opt_u64(&mut acc.reasoning, delta.reasoning);
    add_opt_u64(&mut acc.image_output, delta.image_output);
    acc.total_tokens = acc.total_tokens.saturating_add(delta.total_tokens);
    acc.cost.input += delta.cost.input;
    acc.cost.output += delta.cost.output;
    acc.cost.cache_read += delta.cost.cache_read;
    acc.cost.cache_write += delta.cost.cache_write;
    acc.cost.total += delta.cost.total;
}

/// Extracts `pi-rs.workspace-preset` from a serialized Pi v4 session header's `metadata` map.
pub fn parse_workspace_preset_from_header(header: &RawValue) -> Option<String> {
    let parsed: Value = serde_json::from_str(header.get()).ok()?;
    parsed
        .get("metadata")
        .and_then(Value::as_object)
        .and_then(|meta| meta.get(WORKSPACE_PRESET_METADATA_KEY))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
}

/// Aggregates cumulative [`Usage`] and latest prompt cache-hit rate from Pi v4 session entries.
pub fn aggregate_entries_usage(entries: &[Arc<RawValue>]) -> (Usage, Option<f64>) {
    let mut total = Usage::default();
    let mut latest_cache_hit_rate = None;

    for raw in entries {
        let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(raw.get()) else {
            continue;
        };
        if obj.get("type").and_then(Value::as_str) != Some("message") {
            continue;
        }
        let Some(Value::Object(msg)) = obj.get("message") else {
            continue;
        };
        if msg.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let Some(usage_val) = msg.get("usage") else {
            continue;
        };
        if let Ok(usage) = serde_json::from_value::<Usage>(usage_val.clone()) {
            add_usage_inplace(&mut total, &usage);
            if let Some(rate) = cache_hit_rate(&usage) {
                latest_cache_hit_rate = Some(rate);
            }
        }
    }

    (total, latest_cache_hit_rate)
}

/// Fast, non-blocking `.git/HEAD` branch lookup supporting normal repositories and git worktrees.
pub fn read_fast_git_branch(cwd: &Path) -> Option<String> {
    let mut current = Some(cwd);
    while let Some(dir) = current {
        let dot_git = dir.join(".git");
        if dot_git.is_dir() {
            return read_head_branch(&dot_git.join("HEAD"));
        }
        if dot_git.is_file()
            && let Ok(pointer) = std::fs::read_to_string(&dot_git)
            && let Some(raw_gitdir) = pointer.trim().strip_prefix("gitdir:")
        {
            let gitdir = raw_gitdir.trim();
            let resolved = if Path::new(gitdir).is_absolute() {
                Path::new(gitdir).to_path_buf()
            } else {
                dir.join(gitdir)
            };
            return read_head_branch(&resolved.join("HEAD"));
        }
        current = dir.parent();
    }
    None
}

fn read_head_branch(head_path: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(head_path).ok()?;
    let trimmed = raw.trim();
    if let Some(reference) = trimmed.strip_prefix("ref:") {
        let reference = reference.trim();
        let branch = reference
            .strip_prefix("refs/heads/")
            .unwrap_or(reference)
            .trim();
        return (!branch.is_empty()).then(|| branch.to_string());
    }
    if trimmed.len() >= 7 && trimmed.chars().all(|c| c.is_ascii_hexdigit()) {
        return Some(trimmed[..7].to_string());
    }
    None
}
