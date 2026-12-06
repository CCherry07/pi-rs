//! Session initialization options and model-selection policy.

use std::collections::BTreeMap;
use std::sync::Arc;

use globset::GlobBuilder;
use pi_core::{ModelId, ModelSelection, ModelSpec, PluginId, ProviderId, ThinkingLevel};
use pi_plugin::ScopedModel;
use pi_runtime::PiRuntime;
use serde_json::value::RawValue;

use crate::{
    CompactionSettings, SessionCompactionPolicy, SessionContextBuildOptions, SessionError,
    SessionModel, SessionShellExecutor,
};

#[derive(Clone, Default)]
pub struct AgentSessionOptions {
    pub context: SessionContextBuildOptions,
    pub compaction: CompactionSettings,
    /// Optional product token policy, resolved against the selected model at use
    /// time. Keeps settings discovery/validation outside the generic session.
    pub compaction_settings_resolver: Option<Arc<dyn CompactionSettingsResolver>>,
    /// Optional domain summary policy. Without one, summaries use neutral
    /// prompts and do not interpret tool names or attach domain metadata.
    pub compaction_policy: Option<Arc<dyn SessionCompactionPolicy>>,
    /// Product-level model request to merge with a resumed session model.
    pub initial_model: InitialModelRequest,
    pub model_switch: ModelSwitchPolicy,
    pub settings_writer: Option<Arc<dyn SessionSettingsWriter>>,
    /// Product-owned external-input freshness for this immutable generation.
    /// Managed sessions rebuild transactionally before admitting the next idle
    /// submission; active runs and their queues keep their published generation.
    pub generation_freshness: Option<Arc<dyn GenerationFreshness>>,
    /// Generation-local tools the product enables when restoring a session.
    /// The product owns this policy; session replay only reconciles names
    /// against the new registry and persists the resulting selection.
    pub additional_active_tools: Vec<String>,
    /// Exact product-approved names whose selection may outlive temporary absence
    /// from this generation's registry. This does not select or register tools.
    /// Desired names remain in ordinary v4 selection records; only registered
    /// names reach the runtime and provider. Explicit selection replaces intent.
    /// An empty allowance retains ordinary removed-tool reconciliation.
    pub temporarily_unavailable_tools: Vec<String>,
    /// Exact-name, generation-local selection classifications. An explicit entry
    /// overrides the temporary convenience list, including explicit denial.
    /// Product policy still owns registry visibility and execution grants.
    pub tool_selection_availability: BTreeMap<String, ToolSelectionAvailability>,
    /// Automatic compaction is enabled only when the model context window is
    /// known. Manual compaction remains available without this value.
    pub context_window: Option<u64>,
    /// Tokens reserved outside abandoned-branch summary input. The selected
    /// model context window supplies the total budget.
    pub branch_summary_reserve_tokens: Option<u64>,
    /// Immutable product registration metadata prepared alongside the runtime
    /// and session plugin generations.
    pub runtime_inventory: SessionRuntimeInventory,
    /// Parent session identity recorded for a new session.
    pub parent_session_id: Option<String>,
    /// Exact adapter-provided ID for a new session.
    pub session_id: Option<String>,
    /// Extra durable metadata for a new session header.
    pub header_metadata: Option<Arc<RawValue>>,
    /// Extra top-level header wire fields (for example Pi v4 `"cwd"`).
    pub header_wire_fields: BTreeMap<String, Arc<RawValue>>,
    /// Optional generation-local shell execution adapter. Shell shorthand is
    /// unavailable unless the product explicitly supplies an executor.
    pub shell_executor: Option<Arc<dyn SessionShellExecutor>>,
    /// Session-owned retry policy for transient assistant/provider failures.
    pub retry: AutoRetrySettings,
    pub(crate) initial_model_fallback_message: Option<String>,
}

/// Product classification for an exact desired tool name. This is selection
/// projection, not tool registration or an execution authorization boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolSelectionAvailability {
    /// Prune intent even if the name is registered; explicit selection errors.
    Denied,
    /// Preserve intent while absent; exact accepted registration resolves it.
    TemporarilyUnavailable,
    /// Preserve intent but withhold it even if a matching alias is registered.
    /// Only a later product classification resolves identity ambiguity.
    UnresolvedUntilInventory,
}

/// Checks external inputs without mutating a published generation or session log.
/// A new generation captures a new baseline; failed preparation leaves the old
/// predicate intact so a later submission can retry.
pub trait GenerationFreshness: Send + Sync {
    fn is_stale(&self) -> Result<bool, SessionError>;
}

impl<F> GenerationFreshness for F
where
    F: Fn() -> Result<bool, SessionError> + Send + Sync,
{
    fn is_stale(&self) -> Result<bool, SessionError> {
        self()
    }
}

/// Product-owned per-model token settings. Resolution can fail lazily for an
/// invalid selected model without rejecting unrelated models or session toggles.
pub trait CompactionSettingsResolver: Send + Sync {
    fn resolve(
        &self,
        base: CompactionSettings,
        provider: &ProviderId,
        model: &ModelId,
    ) -> Result<CompactionSettings, SessionError>;
}

/// Bounded, abortable retry policy used by normal assistant turns.
///
/// The initial provider call does not count toward `max_retries`; attempt one
/// waits `base_delay_ms`, attempt two waits twice that amount, and so on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AutoRetrySettings {
    pub enabled: bool,
    pub max_retries: u32,
    pub base_delay_ms: u64,
}

impl Default for AutoRetrySettings {
    fn default() -> Self {
        Self {
            enabled: true,
            max_retries: 3,
            base_delay_ms: 2_000,
        }
    }
}

impl AgentSessionOptions {
    pub fn generation_freshness(mut self, freshness: Arc<dyn GenerationFreshness>) -> Self {
        self.generation_freshness = Some(freshness);
        self
    }
    pub fn settings_writer(mut self, writer: Arc<dyn SessionSettingsWriter>) -> Self {
        self.settings_writer = Some(writer);
        self
    }
    pub fn model_switch(mut self, policy: ModelSwitchPolicy) -> Self {
        self.model_switch = policy;
        self
    }
    pub fn compaction(mut self, compaction: CompactionSettings) -> Self {
        self.compaction = compaction;
        self
    }

    pub fn compaction_settings_resolver(
        mut self,
        resolver: Arc<dyn CompactionSettingsResolver>,
    ) -> Self {
        self.compaction_settings_resolver = Some(resolver);
        self
    }

    pub fn initial_model(mut self, request: InitialModelRequest) -> Self {
        self.initial_model = request;
        self
    }

    pub fn additional_active_tools(mut self, tools: Vec<String>) -> Self {
        self.additional_active_tools = tools;
        self
    }

    pub fn temporarily_unavailable_tools(mut self, tools: Vec<String>) -> Self {
        self.temporarily_unavailable_tools = tools;
        self
    }

    pub fn tool_selection_availability(
        mut self,
        availability: BTreeMap<String, ToolSelectionAvailability>,
    ) -> Self {
        self.tool_selection_availability = availability;
        self
    }

    pub fn context_window(mut self, context_window: u64) -> Self {
        self.context_window = Some(context_window);
        self
    }

    pub fn branch_summary_reserve_tokens(mut self, reserve_tokens: u64) -> Self {
        self.branch_summary_reserve_tokens = Some(reserve_tokens);
        self
    }

    pub fn runtime_inventory(mut self, inventory: SessionRuntimeInventory) -> Self {
        self.runtime_inventory = inventory;
        self
    }

    pub fn shell_executor(mut self, executor: Arc<dyn SessionShellExecutor>) -> Self {
        self.shell_executor = Some(executor);
        self
    }

    pub fn compaction_policy(mut self, policy: Arc<dyn SessionCompactionPolicy>) -> Self {
        self.compaction_policy = Some(policy);
        self
    }

    pub fn retry(mut self, retry: AutoRetrySettings) -> Self {
        self.retry = retry;
        self
    }

    /// Carries the product's initial catalog fallback warning into the first
    /// frontend subscription without persisting it in Pi v4 storage.
    pub fn initial_model_fallback_message(mut self, message: Option<String>) -> Self {
        self.initial_model_fallback_message = message;
        self
    }
}

/// Product choices applied whenever a session selects a different model.
#[derive(Debug, Clone, Default)]
pub struct ModelSwitchPolicy {
    pub scope_patterns: Vec<String>,
    pub default_thinking_level: Option<ThinkingLevel>,
    pub model_thinking_levels: BTreeMap<String, ThinkingLevel>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ModelCycleResult {
    pub model: ModelSpec,
    pub thinking_level: ThinkingLevel,
    pub is_scoped: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionSetting {
    SteeringMode(pi_agent::QueueMode),
    FollowUpMode(pi_agent::QueueMode),
    AutoCompaction(bool),
    AutoRetry(bool),
}

/// Product-owned persistence for explicit session preference changes.
pub trait SessionSettingsWriter: Send + Sync {
    fn write(&self, setting: SessionSetting) -> Result<(), String>;
}

/// Presentation-neutral startup resource entry displayed by interactive frontends.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StartupResourceEntry {
    pub scope: String,
    pub source: Option<String>,
    pub name: String,
    pub path: String,
}

/// Presentation-neutral startup resource diagnostic displayed by interactive frontends.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StartupResourceDiagnostic {
    pub category: String,
    pub message: String,
    pub winner: Option<String>,
    pub loser: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionRuntimeInventory {
    js_extensions: Vec<String>,
    configured_native_plugins: Vec<PluginId>,
    context_files: Vec<StartupResourceEntry>,
    skills: Vec<StartupResourceEntry>,
    prompts: Vec<StartupResourceEntry>,
    theme_paths: Vec<String>,
    diagnostics: Vec<StartupResourceDiagnostic>,
}

impl SessionRuntimeInventory {
    pub fn new(
        js_extensions: impl IntoIterator<Item = String>,
        configured_native_plugins: impl IntoIterator<Item = PluginId>,
    ) -> Self {
        Self {
            js_extensions: js_extensions.into_iter().collect(),
            configured_native_plugins: configured_native_plugins.into_iter().collect(),
            context_files: Vec::new(),
            skills: Vec::new(),
            prompts: Vec::new(),
            theme_paths: Vec::new(),
            diagnostics: Vec::new(),
        }
    }

    pub fn with_context_files(
        mut self,
        context_files: impl IntoIterator<Item = StartupResourceEntry>,
    ) -> Self {
        self.context_files = context_files.into_iter().collect();
        self
    }

    pub fn with_skills(mut self, skills: impl IntoIterator<Item = StartupResourceEntry>) -> Self {
        self.skills = skills.into_iter().collect();
        self
    }

    pub fn with_prompts(mut self, prompts: impl IntoIterator<Item = StartupResourceEntry>) -> Self {
        self.prompts = prompts.into_iter().collect();
        self
    }

    pub fn with_theme_paths(mut self, theme_paths: impl IntoIterator<Item = String>) -> Self {
        self.theme_paths = theme_paths.into_iter().collect();
        self
    }

    pub fn with_diagnostics(
        mut self,
        diagnostics: impl IntoIterator<Item = StartupResourceDiagnostic>,
    ) -> Self {
        self.diagnostics = diagnostics.into_iter().collect();
        self
    }

    pub fn js_extensions(&self) -> &[String] {
        &self.js_extensions
    }

    pub fn configured_native_plugins(&self) -> &[PluginId] {
        &self.configured_native_plugins
    }

    pub fn context_files(&self) -> &[StartupResourceEntry] {
        &self.context_files
    }

    pub fn skills(&self) -> &[StartupResourceEntry] {
        &self.skills
    }

    pub fn prompts(&self) -> &[StartupResourceEntry] {
        &self.prompts
    }

    pub fn theme_paths(&self) -> &[String] {
        &self.theme_paths
    }

    pub fn diagnostics(&self) -> &[StartupResourceDiagnostic] {
        &self.diagnostics
    }
}

/// A model selected before an `AgentSession` restores the rest of its context.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InitialModelSelection {
    pub model: SessionModel,
    /// Present when a higher-priority session model could not be restored.
    pub fallback_message: Option<String>,
}

/// Inputs ordered by product policy rather than by registry implementation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InitialModelRequest {
    pub requested_provider: Option<ProviderId>,
    pub requested_model: Option<String>,
    pub session_model: Option<SessionModel>,
    pub settings_provider: Option<ProviderId>,
    pub settings_model: Option<String>,
}

impl InitialModelRequest {
    pub fn requested(mut self, provider: impl Into<ProviderId>, model: impl Into<String>) -> Self {
        self.requested_provider = Some(provider.into());
        self.requested_model = Some(model.into());
        self
    }

    pub fn session(mut self, model: Option<SessionModel>) -> Self {
        self.session_model = model;
        self
    }

    pub fn settings(mut self, provider: Option<ProviderId>, model: Option<String>) -> Self {
        self.settings_provider = provider;
        self.settings_model = model;
        self
    }

    /// Resolves this request against one immutable runtime generation without
    /// changing the runtime's active model.
    pub fn resolve(
        self,
        runtime: &PiRuntime,
    ) -> Result<InitialModelSelection, InitialModelResolveError> {
        let state = runtime.agent().state();
        InitialModelResolver::new(
            runtime.available_models(),
            SessionModel {
                provider: state.provider_id,
                model_id: state.model_id,
            },
        )
        .resolve(self)
    }

    /// Resolves this request and applies the selected model to the runtime.
    pub fn select(
        self,
        runtime: &PiRuntime,
    ) -> Result<InitialModelSelection, InitialModelResolveError> {
        let selection = self.resolve(runtime)?;
        let state = runtime.agent().state();
        if state.provider_id != selection.model.provider
            || state.model_id != selection.model.model_id
        {
            runtime
                .set_model(
                    selection.model.provider.clone(),
                    selection.model.model_id.clone(),
                )
                .map_err(|error| InitialModelResolveError::Apply(error.to_string()))?;
        }
        if let Some(model) = runtime.model(&selection.model.provider, &selection.model.model_id) {
            let effective = model.clamp_thinking_level(state.thinking_level);
            if effective != state.thinking_level {
                runtime
                    .set_thinking_level(effective)
                    .map_err(|error| InitialModelResolveError::Apply(error.to_string()))?;
            }
        }
        Ok(selection)
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum InitialModelResolveError {
    #[error("requested model must not be empty")]
    EmptyRequestedModel,
    #[error("model {reference:?} is ambiguous; use provider/model ({matches})")]
    Ambiguous { reference: String, matches: String },
    #[error("model {reference:?} was not found in the registered model catalog")]
    NotFound { reference: String },
    #[error("failed to apply initial model: {0}")]
    Apply(String),
}

/// Pure initial-model policy over one immutable runtime catalog snapshot.
///
/// Priority is: explicit request, restorable session model, the current
/// settings default, first catalog model, then the runtime's configured
/// fallback. Loading models and resolving credentials remain responsibilities
/// of provider/catalog plugins.
struct InitialModelResolver {
    models: Vec<ModelSpec>,
    runtime_default: SessionModel,
}

impl InitialModelResolver {
    fn new(models: Vec<ModelSpec>, runtime_default: SessionModel) -> Self {
        Self {
            models,
            runtime_default,
        }
    }

    fn resolve(
        &self,
        request: InitialModelRequest,
    ) -> Result<InitialModelSelection, InitialModelResolveError> {
        if let Some(reference) = request.requested_model.as_deref() {
            return self.resolve_requested(request.requested_provider.as_ref(), reference);
        }

        let mut fallback_message = None;
        if let Some(session_model) = request.session_model {
            if self.models.is_empty() || self.contains(&session_model) {
                return Ok(InitialModelSelection {
                    model: session_model,
                    fallback_message: None,
                });
            }
            fallback_message = Some(format!(
                "Session model {}/{} is not in the registered catalog",
                session_model.provider, session_model.model_id
            ));
        }

        if let (Some(provider), Some(model_id)) =
            (request.settings_provider, request.settings_model)
        {
            if let Some(model) = self
                .models
                .iter()
                .find(|model| model.provider == provider && model.id.as_str() == model_id.trim())
            {
                return Ok(InitialModelSelection {
                    model: to_session_model(model),
                    fallback_message,
                });
            }
            let message = format!(
                "Settings model {}/{} is not in the registered model catalog",
                provider, model_id
            );
            fallback_message = Some(match fallback_message {
                Some(existing) => format!("{existing}; {message}"),
                None => message,
            });
        }

        if let Some(model) = self.models.first() {
            return Ok(InitialModelSelection {
                model: to_session_model(model),
                fallback_message: fallback_message
                    .map(|message| format!("{message}; using {}/{}", model.provider, model.id)),
            });
        }

        Ok(InitialModelSelection {
            model: self.runtime_default.clone(),
            fallback_message,
        })
    }

    fn resolve_requested(
        &self,
        requested_provider: Option<&ProviderId>,
        reference: &str,
    ) -> Result<InitialModelSelection, InitialModelResolveError> {
        let reference = reference.trim();
        if reference.is_empty() {
            return Err(InitialModelResolveError::EmptyRequestedModel);
        }

        if self.models.is_empty() {
            let provider = requested_provider
                .cloned()
                .unwrap_or_else(|| self.runtime_default.provider.clone());
            return Ok(requested_selection(provider, reference));
        }

        let mut matches = self.requested_matches(requested_provider, reference);
        matches.sort_by(|left, right| {
            left.provider
                .cmp(&right.provider)
                .then_with(|| left.id.cmp(&right.id))
        });
        matches.dedup_by(|left, right| left.provider == right.provider && left.id == right.id);

        match matches.as_slice() {
            [model] => Ok(InitialModelSelection {
                model: to_session_model(model),
                fallback_message: None,
            }),
            [] => {
                // An explicit provider may intentionally use a model that is
                // absent from the catalog (for example an OpenAI-compatible
                // endpoint). The runtime validates that the provider itself
                // is registered when the selection is applied.
                if let Some(provider) = requested_provider {
                    return Ok(requested_selection(provider.clone(), reference));
                }
                Err(InitialModelResolveError::NotFound {
                    reference: reference.to_string(),
                })
            }
            models => Err(InitialModelResolveError::Ambiguous {
                reference: reference.to_string(),
                matches: models
                    .iter()
                    .map(|model| format!("{}/{}", model.provider, model.id))
                    .collect::<Vec<_>>()
                    .join(", "),
            }),
        }
    }

    fn requested_matches<'a>(
        &'a self,
        requested_provider: Option<&ProviderId>,
        reference: &str,
    ) -> Vec<&'a ModelSpec> {
        if let Some(provider) = requested_provider {
            let model_reference = strip_provider_prefix(reference, provider).unwrap_or(reference);
            return self
                .models
                .iter()
                .filter(|model| {
                    eq_ignore_case(model.provider.as_str(), provider.as_str())
                        && model_matches(model, model_reference)
                })
                .collect();
        }

        if let Some((provider_reference, model_reference)) = reference.split_once('/')
            && self
                .models
                .iter()
                .any(|model| eq_ignore_case(model.provider.as_str(), provider_reference))
        {
            let provider_matches = self
                .models
                .iter()
                .filter(|model| {
                    eq_ignore_case(model.provider.as_str(), provider_reference)
                        && model_matches(model, model_reference)
                })
                .collect::<Vec<_>>();
            if !provider_matches.is_empty() {
                return provider_matches;
            }
        }

        // A model id may itself contain a slash. If a known provider prefix
        // did not produce a match, retry the complete reference as a raw id,
        // matching Pi's provider/model inference fallback.
        self.models
            .iter()
            .filter(|model| {
                model_matches(model, reference)
                    || eq_ignore_case(&format!("{}/{}", model.provider, model.id), reference)
            })
            .collect()
    }

    fn contains(&self, requested: &SessionModel) -> bool {
        self.models
            .iter()
            .any(|model| model.provider == requested.provider && model.id == requested.model_id)
    }
}

/// Validates an isolated session's explicit model against the configured scope.
/// Inherited selections retain the parent's accepted model. An absent scope is
/// unrestricted; a configured empty scope admits no explicit selection.
pub fn validate_initial_model_scope(
    model: &ModelSelection,
    source: AgentSessionInitialModelSource,
    patterns: Option<&[String]>,
    models: &[ModelSpec],
) -> Result<(), SessionError> {
    if source == AgentSessionInitialModelSource::Inherited {
        return Ok(());
    }
    let Some(patterns) = patterns else {
        return Ok(());
    };
    let allowed = resolve_model_scope(patterns, models);
    if allowed.iter().any(|candidate| {
        candidate.model.provider == model.provider && candidate.model.id == model.model_id
    }) {
        Ok(())
    } else {
        Err(SessionError::Runtime(format!(
            "isolated session model {}/{} is outside the configured model scope",
            model.provider, model.model_id
        )))
    }
}

/// Resolves Pi `enabledModels`/`--models` patterns against an immutable
/// available catalog while preserving pattern and catalog order.
pub fn resolve_model_scope(patterns: &[String], models: &[ModelSpec]) -> Vec<ScopedModel> {
    let mut scoped = Vec::new();
    for raw_pattern in patterns {
        let pattern = raw_pattern.trim();
        if pattern.is_empty() {
            continue;
        }
        let (model_pattern, thinking_level) = split_thinking_level(pattern, models);
        let has_glob = model_pattern
            .chars()
            .any(|character| matches!(character, '*' | '?' | '['));
        if has_glob {
            let Ok(glob) = GlobBuilder::new(model_pattern)
                .case_insensitive(true)
                .literal_separator(false)
                .build()
            else {
                continue;
            };
            let matcher = glob.compile_matcher();
            for model in models {
                let full_id = format!("{}/{}", model.provider, model.id);
                if matcher.is_match(&full_id) || matcher.is_match(model.id.as_str()) {
                    push_scoped_model(&mut scoped, model, thinking_level);
                }
            }
        } else if let Some(model) = models.iter().find(|model| {
            eq_ignore_case(model.id.as_str(), model_pattern)
                || eq_ignore_case(&model.name, model_pattern)
                || eq_ignore_case(&format!("{}/{}", model.provider, model.id), model_pattern)
        }) {
            push_scoped_model(&mut scoped, model, thinking_level);
        }
    }
    scoped
}

fn split_thinking_level<'a>(
    pattern: &'a str,
    models: &[ModelSpec],
) -> (&'a str, Option<ThinkingLevel>) {
    let full_pattern_is_model = models.iter().any(|model| {
        eq_ignore_case(model.id.as_str(), pattern)
            || eq_ignore_case(&format!("{}/{}", model.provider, model.id), pattern)
    });
    if full_pattern_is_model {
        return (pattern, None);
    }
    let Some((model_pattern, suffix)) = pattern.rsplit_once(':') else {
        return (pattern, None);
    };
    let level = match suffix.to_ascii_lowercase().as_str() {
        "off" => ThinkingLevel::Off,
        "minimal" => ThinkingLevel::Minimal,
        "low" => ThinkingLevel::Low,
        "medium" => ThinkingLevel::Medium,
        "high" => ThinkingLevel::High,
        "xhigh" => ThinkingLevel::XHigh,
        "max" => ThinkingLevel::Max,
        _ => return (pattern, None),
    };
    (model_pattern, Some(level))
}

fn push_scoped_model(
    scoped: &mut Vec<ScopedModel>,
    model: &ModelSpec,
    thinking_level: Option<ThinkingLevel>,
) {
    if scoped.iter().any(|candidate| {
        candidate.model.provider == model.provider && candidate.model.id == model.id
    }) {
        return;
    }
    scoped.push(ScopedModel {
        model: model.clone(),
        thinking_level,
    });
}

fn requested_selection(provider: ProviderId, reference: &str) -> InitialModelSelection {
    let model_reference = strip_provider_prefix(reference, &provider).unwrap_or(reference);
    InitialModelSelection {
        model: SessionModel {
            provider,
            model_id: ModelId::new(model_reference),
        },
        fallback_message: None,
    }
}

fn to_session_model(model: &ModelSpec) -> SessionModel {
    SessionModel {
        provider: model.provider.clone(),
        model_id: model.id.clone(),
    }
}

fn strip_provider_prefix<'a>(reference: &'a str, provider: &ProviderId) -> Option<&'a str> {
    let (prefix, model) = reference.split_once('/')?;
    eq_ignore_case(prefix, provider.as_str()).then_some(model)
}

fn model_matches(model: &ModelSpec, reference: &str) -> bool {
    eq_ignore_case(model.id.as_str(), reference) || eq_ignore_case(&model.name, reference)
}

fn eq_ignore_case(left: &str, right: &str) -> bool {
    left.eq_ignore_ascii_case(right)
}

/// Fully resolved initial runtime state for a fresh agent session.
///
/// This type is product-policy agnostic: isolated-session inheritance and
/// capability ceilings are resolved by the owning session manager before
/// the runtime factory receives it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentSessionInitialState {
    pub model: ModelSelection,
    /// Allows product policy to distinguish an explicit child selection from
    /// faithful inheritance of a model already accepted by the parent.
    pub model_source: AgentSessionInitialModelSource,
    pub thinking_level: ThinkingLevel,
    pub active_tools: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentSessionInitialModelSource {
    Inherited,
    Requested,
}

impl AgentSessionInitialState {
    /// Applies the complete state to a built runtime before session creation.
    pub(crate) fn apply_to(&self, runtime: &PiRuntime) -> Result<(), SessionError> {
        if let Some(model) = runtime.model(&self.model.provider, &self.model.model_id)
            && !model.supports_thinking_level(self.thinking_level)
        {
            return Err(SessionError::Runtime(format!(
                "thinking level {} is unsupported by {}/{}",
                self.thinking_level.as_str(),
                self.model.provider,
                self.model.model_id
            )));
        }
        let current = runtime.agent().state();
        if current.provider_id != self.model.provider || current.model_id != self.model.model_id {
            runtime.set_model(self.model.provider.clone(), self.model.model_id.clone())?;
        }
        if current.thinking_level != self.thinking_level {
            runtime.set_thinking_level(self.thinking_level)?;
        }
        if current.active_tools != self.active_tools {
            runtime.set_active_tools(self.active_tools.clone())?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoredSessionConfiguration {
    /// Desired selection on the current branch after accepted recovery writes.
    pub active_tools: RestoredToolSelection,
    /// Stable, deduplicated candidate names from the initial header and selection
    /// records across all branches/lanes, including accepted recovery writes.
    /// These are policy inputs, not an active selection or a capability grant.
    pub historical_selected_tool_names: Vec<String>,
}

/// A restored journal can intentionally select no tools, or have no selection record at all.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RestoredToolSelection {
    RuntimeDefault,
    Selected(Vec<String>),
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model(provider: &str, id: &str, name: &str) -> ModelSpec {
        ModelSpec::new(provider, id, name, "openai-completions")
    }

    fn fallback() -> SessionModel {
        SessionModel {
            provider: ProviderId::new("fallback"),
            model_id: ModelId::new("fallback-model"),
        }
    }

    #[test]
    fn model_scope_preserves_pattern_order_thinking_levels_and_deduplicates() {
        let models = vec![
            model("anthropic", "claude-sonnet", "Sonnet"),
            model("anthropic", "claude-haiku", "Haiku"),
            model("gateway", "model:exact", "Colon Model"),
        ];

        let scoped = resolve_model_scope(
            &[
                "anthropic/*:high".to_string(),
                "model:exact".to_string(),
                "claude-sonnet".to_string(),
            ],
            &models,
        );

        assert_eq!(scoped.len(), 3);
        assert_eq!(scoped[0].model.id.as_str(), "claude-sonnet");
        assert_eq!(scoped[0].thinking_level, Some(ThinkingLevel::High));
        assert_eq!(scoped[1].model.id.as_str(), "claude-haiku");
        assert_eq!(scoped[1].thinking_level, Some(ThinkingLevel::High));
        assert_eq!(scoped[2].model.id.as_str(), "model:exact");
        assert_eq!(scoped[2].thinking_level, None);
    }

    #[test]
    fn initial_model_scope_preserves_inherited_selections_outside_the_catalog_and_scope() {
        let inherited = ModelSelection {
            provider: ProviderId::new("custom"),
            model_id: ModelId::new("unlisted"),
        };
        let models = [model("catalog", "listed", "Listed")];
        let patterns = ["catalog/*".to_string()];

        for scope in [None, Some(patterns.as_slice()), Some([].as_slice())] {
            validate_initial_model_scope(
                &inherited,
                AgentSessionInitialModelSource::Inherited,
                scope,
                &models,
            )
            .unwrap();
        }
    }

    #[test]
    fn initial_model_scope_allows_explicit_selection_matching_a_scoped_catalog_model() {
        let requested = ModelSelection {
            provider: ProviderId::new("catalog"),
            model_id: ModelId::new("listed"),
        };
        let models = [model("catalog", "listed", "Listed")];
        for pattern in ["catalog/listed", "catalog/*:high"] {
            validate_initial_model_scope(
                &requested,
                AgentSessionInitialModelSource::Requested,
                Some(&[pattern.to_string()]),
                &models,
            )
            .unwrap();
        }
    }

    #[test]
    fn initial_model_scope_rejects_explicit_selection_outside_the_scope() {
        let requested = ModelSelection {
            provider: ProviderId::new("other"),
            model_id: ModelId::new("shared"),
        };
        let models = [
            model("catalog", "shared", "Shared"),
            model("other", "shared", "Shared"),
        ];

        let error = validate_initial_model_scope(
            &requested,
            AgentSessionInitialModelSource::Requested,
            Some(&["catalog/*".to_string()]),
            &models,
        )
        .unwrap_err();

        assert!(matches!(
            error,
            SessionError::Runtime(message)
                if message == "isolated session model other/shared is outside the configured model scope"
        ));
    }

    #[test]
    fn initial_model_scope_without_configuration_allows_explicit_unlisted_selection() {
        validate_initial_model_scope(
            &ModelSelection {
                provider: ProviderId::new("custom"),
                model_id: ModelId::new("unlisted"),
            },
            AgentSessionInitialModelSource::Requested,
            None,
            &[],
        )
        .unwrap();
    }

    #[test]
    fn initial_model_scope_rejects_empty_or_unmatched_configured_scopes() {
        let requested = ModelSelection {
            provider: ProviderId::new("catalog"),
            model_id: ModelId::new("listed"),
        };
        let models = [model("catalog", "listed", "Listed")];
        let all_models = ["*".to_string()];
        for (patterns, catalog) in [
            ([].as_slice(), models.as_slice()),
            (all_models.as_slice(), [].as_slice()),
        ] {
            assert!(
                validate_initial_model_scope(
                    &requested,
                    AgentSessionInitialModelSource::Requested,
                    Some(patterns),
                    catalog,
                )
                .is_err()
            );
        }
    }

    #[test]
    fn initial_model_selection_clamps_thinking_to_model_capabilities() {
        struct Catalog;

        #[pi_plugin::provider_plugin]
        impl pi_plugin::ProviderPlugin for Catalog {
            fn id(&self) -> pi_core::PluginId {
                pi_core::PluginId::new("thinking-catalog")
            }

            fn register(
                &self,
                context: &mut pi_plugin::ProviderRegisterContext<'_>,
            ) -> pi_plugin::Result<()> {
                let mut model = ModelSpec::new("scripted", "sparse", "Sparse", "test");
                model.reasoning = true;
                for level in ["minimal", "low", "medium"] {
                    model.thinking_level_map.insert(level.to_string(), None);
                }
                context.register_model(model)
            }
        }

        let runtime = PiRuntime::builder()
            .provider(pi_test_support::ScriptedProviderPlugin::scripted([]))
            .provider(Catalog)
            .agent_options(pi_agent::AgentOptions {
                provider_id: ProviderId::new("scripted"),
                model_id: ModelId::new("test"),
                thinking_level: ThinkingLevel::Low,
                ..pi_agent::AgentOptions::default()
            })
            .build()
            .unwrap();

        InitialModelRequest::default()
            .requested("scripted", "sparse")
            .select(&runtime)
            .unwrap();

        assert_eq!(runtime.agent().state().thinking_level, ThinkingLevel::High);
    }

    #[test]
    fn explicit_unique_model_id_wins_across_providers() {
        let resolver = InitialModelResolver::new(
            vec![model("one", "alpha", "Alpha"), model("two", "beta", "Beta")],
            fallback(),
        );

        let selected = resolver
            .resolve(InitialModelRequest {
                requested_model: Some("beta".to_string()),
                ..InitialModelRequest::default()
            })
            .unwrap();

        assert_eq!(selected.model.provider.as_str(), "two");
        assert_eq!(selected.model.model_id.as_str(), "beta");
    }

    #[test]
    fn explicit_provider_allows_a_custom_model_id() {
        let resolver =
            InitialModelResolver::new(vec![model("other", "registered", "Registered")], fallback());

        let selected = resolver
            .resolve(InitialModelRequest::default().requested("custom", "unlisted"))
            .unwrap();

        assert_eq!(selected.model.provider.as_str(), "custom");
        assert_eq!(selected.model.model_id.as_str(), "unlisted");
    }

    #[test]
    fn ambiguous_bare_model_requires_a_provider() {
        let resolver = InitialModelResolver::new(
            vec![
                model("one", "shared", "Shared"),
                model("two", "shared", "Shared"),
            ],
            fallback(),
        );

        let error = resolver
            .resolve(InitialModelRequest {
                requested_model: Some("shared".to_string()),
                ..InitialModelRequest::default()
            })
            .unwrap_err();

        assert!(matches!(error, InitialModelResolveError::Ambiguous { .. }));
        assert!(error.to_string().contains("one/shared, two/shared"));
    }

    #[test]
    fn slash_model_id_falls_back_after_provider_inference_misses() {
        let resolver = InitialModelResolver::new(
            vec![
                model("openai", "different", "Different"),
                model("gateway", "openai/gpt-4o", "GPT-4o via Gateway"),
            ],
            fallback(),
        );

        let selected = resolver
            .resolve(InitialModelRequest {
                requested_model: Some("openai/gpt-4o".to_string()),
                ..InitialModelRequest::default()
            })
            .unwrap();

        assert_eq!(selected.model.provider.as_str(), "gateway");
        assert_eq!(selected.model.model_id.as_str(), "openai/gpt-4o");
    }

    #[test]
    fn session_model_wins_when_it_still_exists() {
        let resolver = InitialModelResolver::new(
            vec![model("one", "alpha", "Alpha"), model("two", "beta", "Beta")],
            fallback(),
        );

        let selected = resolver
            .resolve(InitialModelRequest::default().session(Some(SessionModel {
                provider: ProviderId::new("two"),
                model_id: ModelId::new("beta"),
            })))
            .unwrap();

        assert_eq!(selected.model.provider.as_str(), "two");
    }

    #[test]
    fn restorable_session_model_precedes_the_settings_default() {
        let resolver = InitialModelResolver::new(
            vec![model("one", "alpha", "Alpha"), model("two", "beta", "Beta")],
            fallback(),
        );

        let selected = resolver
            .resolve(
                InitialModelRequest::default()
                    .session(Some(SessionModel {
                        provider: ProviderId::new("two"),
                        model_id: ModelId::new("beta"),
                    }))
                    .settings(Some(ProviderId::new("one")), Some("alpha".to_string())),
            )
            .unwrap();

        assert_eq!(selected.model.provider.as_str(), "two");
        assert_eq!(selected.model.model_id.as_str(), "beta");
    }

    #[test]
    fn settings_default_precedes_the_catalog_default() {
        let resolver = InitialModelResolver::new(
            vec![model("one", "alpha", "Alpha"), model("two", "beta", "Beta")],
            fallback(),
        );

        let selected = resolver
            .resolve(
                InitialModelRequest::default()
                    .settings(Some(ProviderId::new("two")), Some("beta".to_string())),
            )
            .unwrap();

        assert_eq!(selected.model.provider.as_str(), "two");
        assert_eq!(selected.model.model_id.as_str(), "beta");
    }

    #[test]
    fn missing_settings_default_falls_back_with_a_diagnostic() {
        let resolver =
            InitialModelResolver::new(vec![model("catalog", "first", "First")], fallback());

        let selected = resolver
            .resolve(
                InitialModelRequest::default()
                    .settings(Some(ProviderId::new("removed")), Some("old".to_string())),
            )
            .unwrap();

        assert_eq!(selected.model.provider.as_str(), "catalog");
        let diagnostic = selected.fallback_message.expect("fallback diagnostic");
        assert!(diagnostic.contains("Settings model removed/old"));
        assert!(diagnostic.contains("using catalog/first"));
    }

    #[test]
    fn removed_session_model_falls_back_with_a_diagnostic() {
        let resolver =
            InitialModelResolver::new(vec![model("catalog", "first", "First")], fallback());

        let selected = resolver
            .resolve(InitialModelRequest::default().session(Some(SessionModel {
                provider: ProviderId::new("removed"),
                model_id: ModelId::new("old"),
            })))
            .unwrap();

        assert_eq!(selected.model.provider.as_str(), "catalog");
        assert!(selected.fallback_message.is_some());
    }

    #[test]
    fn catalog_default_precedes_the_runtime_fallback() {
        let resolver =
            InitialModelResolver::new(vec![model("catalog", "first", "First")], fallback());
        let selected = resolver.resolve(InitialModelRequest::default()).unwrap();

        assert_eq!(selected.model.provider.as_str(), "catalog");
    }

    #[test]
    fn empty_catalog_preserves_the_runtime_fallback() {
        let resolver = InitialModelResolver::new(Vec::new(), fallback());
        let selected = resolver.resolve(InitialModelRequest::default()).unwrap();

        assert_eq!(selected.model, fallback());
    }
}
