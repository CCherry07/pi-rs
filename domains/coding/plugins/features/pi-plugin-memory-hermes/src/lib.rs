#![deny(unsafe_code)]

//! Hermes Agent memory and self-improvement, adapted to Pi generations.
//! Upstream baseline: NousResearch/hermes-agent e629c900a87622ddcc31f67a4b4a756b239fbaf0.

mod commands;
mod config;
mod core_memory;
mod index;
mod model;
mod preparation;
mod presentation;
mod providers;
mod review;
mod security;
mod skills;
mod tools;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use pi_core::{AbortHandle, PluginId, RunId};
use pi_plugin::{
    AgentEndEvent, AgentPluginContext, AgentSettledEvent, AgentStartEvent, BeforeAgentStartEvent,
    BeforeAgentStartPatch, MessageEndEvent, MessageEndPatch, NoticeLevel, Plugin, PluginError,
    RegisterContext, ToolCallBlock, ToolCallEvent, ToolCallPatch, TurnEndEvent,
};
use pi_session::{
    SessionBeforeCompactEvent, SessionPluginContext, SessionShutdownEvent, SessionShutdownReason,
    SessionStartEvent,
};
use pi_workspace::CodingContextExt;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::value::RawValue;

use crate::config::HermesMemoryConfig;
use crate::core_memory::CoreMemoryStore;
use crate::index::SearchIndex;
use crate::model::{MarkdownSyncResult, StoreError};
use crate::providers::{
    MemoryCoordinator, PreCompressPayload, PrefetchInput, ProviderInitContext, SessionEndPayload,
    TurnSyncPayload,
};
use crate::review::{
    ReviewScheduler,
    execution::{HermesRunLease, HermesRunState, HermesRuns},
    flush, transport,
};
use crate::skills::SkillLibraryStore;

pub use preparation::HermesMemoryOptions;
pub use presentation::HermesMemoryPresenter;
pub use providers::{
    ExternalMemoryProvider, ExternalToolSpec, PreCompressPayload as ExternalPreCompressPayload,
    PrefetchInput as ExternalPrefetchInput, ProviderError,
    ProviderInitContext as ExternalProviderInitContext,
    SessionEndPayload as ExternalSessionEndPayload, TurnSyncPayload as ExternalTurnSyncPayload,
};
pub use skills::curator;

pub const HERMES_MEMORY_PLUGIN_ID: &str = "memory-hermes";

pub(crate) fn parse_json<T: DeserializeOwned>(raw: &RawValue) -> serde_json::Result<T> {
    let mut deserializer = serde_json::Deserializer::from_str(raw.get());
    deserializer.disable_recursion_limit();
    let value = T::deserialize(&mut deserializer)?;
    deserializer.end()?;
    Ok(value)
}

pub(crate) fn raw_json<T: Serialize>(value: &T) -> Arc<RawValue> {
    Arc::from(serde_json::value::to_raw_value(value).expect("JSON values serialize as raw JSON"))
}

pub(crate) fn sync_markdown_memories(
    core_memory: &CoreMemoryStore,
    index: &SearchIndex,
) -> Result<MarkdownSyncResult, StoreError> {
    let snapshot = core_memory.collect_index_snapshot()?;
    let entries_scanned = snapshot.records.len();
    let mirror = index.sync_memories(&snapshot.records)?;
    let project_count = mirror
        .mirrored_projects
        .into_iter()
        .chain(snapshot.project_names)
        .collect::<HashSet<_>>()
        .len();
    Ok(MarkdownSyncResult {
        files_scanned: snapshot.files_scanned,
        entries_scanned,
        imported: mirror.imported,
        skipped: mirror.skipped,
        removed: mirror.removed,
        project_count,
        warnings: Vec::new(),
    })
}

pub struct HermesMemoryPlugin {
    core_memory: Arc<CoreMemoryStore>,
    index: Arc<SearchIndex>,
    skills: Arc<SkillLibraryStore>,
    coordinator: Arc<MemoryCoordinator>,
    review: Arc<ReviewScheduler>,
    config: HermesMemoryConfig,
    runs: Arc<HermesRuns>,
    foreground_runs: Mutex<HashMap<RunId, ForegroundRun>>,
    live_index: Mutex<Option<BackgroundTask>>,
    backfill: Mutex<Option<BackgroundTask>>,
    external_sync: Mutex<Option<BackgroundTask>>,
    config_warning_emitted: AtomicBool,
    curator_worker: Mutex<Option<curator::Worker>>,
}

struct ForegroundRun {
    session_id: Option<String>,
    _lease: HermesRunLease,
    _activity: Vec<curator::metadata::ActivityLease>,
}

struct BackgroundTask {
    abort: AbortHandle,
    task: tokio::task::JoinHandle<()>,
}

pub use skills::ManagedSkillRoots;

/// Scoped Pi-native skill roots managed by Hermes. The ordinary Skills plugin remains
/// the parser/catalog owner and consumes these paths while building a generation.
pub fn discover_managed_skill_roots(
    agent_dir: &Path,
    cwd: &Path,
    project_trusted: bool,
) -> ManagedSkillRoots {
    SkillLibraryStore::discover_managed_skill_roots(agent_dir, cwd, project_trusted)
}

/// Pi-native roots managed by Hermes in flat path order.
pub fn managed_skill_roots(agent_dir: &Path, cwd: &Path, project_trusted: bool) -> Vec<PathBuf> {
    SkillLibraryStore::managed_skill_roots(agent_dir, cwd, project_trusted)
}

/// Returns `true` when the enclosing Git checkout defines `.hermes/skills` and
/// therefore requires project trust before loading.
pub fn has_trust_requiring_project_skills(cwd: &Path) -> bool {
    skills::has_trust_requiring_project_skills(cwd)
}

#[pi_plugin::plugin]
impl Plugin for HermesMemoryPlugin {
    type Options = HermesMemoryOptions;

    fn prepare(
        context: &pi_plugin::PrepareContext,
        options: Self::Options,
    ) -> pi_plugin::PrepareResult<Option<Self>> {
        preparation::prepare(context, options)
    }

    fn id(&self) -> PluginId {
        PluginId::new(HERMES_MEMORY_PLUGIN_ID)
    }

    fn register(&self, context: &mut RegisterContext<'_>) -> pi_plugin::Result<()> {
        curator::register(
            context,
            Arc::clone(&self.skills),
            self.config.clone(),
            Arc::clone(&self.runs),
        )?;
        commands::register(
            context,
            commands::CommandServices {
                core_memory: Arc::clone(&self.core_memory),
                index: Arc::clone(&self.index),
                skills: Arc::clone(&self.skills),
                coordinator: Arc::clone(&self.coordinator),
                runs: Arc::clone(&self.runs),
                config: self.config.clone(),
                review: Arc::clone(&self.review),
            },
        )?;
        tools::register(
            context,
            Arc::clone(&self.core_memory),
            Arc::clone(&self.index),
            Arc::clone(&self.skills),
            Arc::clone(&self.coordinator),
            Arc::clone(&self.runs),
            self.config.session_search_variant,
        )
    }

    async fn agent_start(
        &self,
        context: AgentPluginContext,
        _: AgentStartEvent,
    ) -> Result<(), PluginError> {
        let cwd = context
            .require_cwd()
            .map_err(|error| hook_error(self, "agent_start", error))?;
        let activity = if context.session.execution_origin().ok()
            == Some(pi_plugin::SessionExecutionOrigin::User)
        {
            self.skills
                .curator_targets(&cwd)
                .into_iter()
                .filter(|target| target.root.exists())
                .filter_map(|target| curator::metadata::ActivityLease::acquire(&target.root).ok())
                .collect()
        } else {
            Vec::new()
        };
        let lease = self
            .runs
            .attach(
                context.run_id().clone(),
                Arc::new(HermesRunState::default()),
            )
            .map_err(|error| hook_error(self, "agent_start", error))?;
        self.foreground_runs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(
                context.run_id().clone(),
                ForegroundRun {
                    session_id: context.session.id().ok(),
                    _lease: lease,
                    _activity: activity,
                },
            );
        Ok(())
    }

    async fn agent_end(
        &self,
        context: AgentPluginContext,
        _: AgentEndEvent,
    ) -> Result<(), PluginError> {
        if let Some(cwd) = context.cwd() {
            for target in self.skills.curator_targets(&cwd) {
                curator::runtime::observe_foreground(&target.root, &context);
            }
        }
        self.foreground_runs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(context.run_id());
        Ok(())
    }

    async fn before_agent_start(
        &self,
        context: AgentPluginContext,
        event: BeforeAgentStartEvent,
    ) -> Result<BeforeAgentStartPatch, PluginError> {
        let session_id = context.session.id()?;
        tokio::join!(
            stop_background_task(&self.live_index, Duration::from_secs(2)),
            stop_background_task(&self.backfill, Duration::from_secs(2)),
            stop_background_task(&self.external_sync, Duration::from_secs(2)),
            self.review.cancel_review(&session_id),
        );
        if let Some(worker) = self
            .curator_worker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
        {
            worker.cancel_run();
        }
        let cwd = context
            .require_cwd()
            .map_err(|error| hook_error(self, "before_agent_start", error))?;
        for target in self.skills.curator_targets(&cwd) {
            curator::runtime::observe_foreground(&target.root, &context);
        }
        self.skills.bind_project(&cwd);
        let is_subagent =
            context.session.execution_origin()? == pi_plugin::SessionExecutionOrigin::Subagent;
        let mut prompt_contributions = self.core_memory.prompt_contributions();
        if let Some(external_session_block) = self.coordinator.cached_system_contribution() {
            prompt_contributions.push(external_session_block);
        }
        if self.coordinator.has_external()
            && let Some(user_prompt) = latest_user_prompt(&event.input_messages)
        {
            let input = PrefetchInput {
                session_id: session_id.clone(),
                user_prompt,
                cwd: cwd.clone(),
                is_subagent,
            };
            let run_signal = context.signal().clone();
            let prefetched = tokio::select! {
                outcome = self.coordinator.prefetch_contribution(&input) => Some(outcome),
                () = run_signal.wait() => None,
            };
            if let Some((block, warning)) = prefetched {
                if let Some(warning) = warning {
                    context.report_hook_error("external_memory_prefetch", warning);
                }
                if let Some(block) = block {
                    prompt_contributions.push(block);
                }
            }
        }
        let mut addition = prompt_contributions
            .iter()
            .map(|part| part.text.as_str())
            .collect::<Vec<_>>()
            .join("\n\n");
        if !addition.is_empty() && is_subagent {
            addition.push_str(
                "\n\nThis inherited memory context is read-only in this subagent. Durable memory changes belong to the parent session.",
            );
        }
        if addition.is_empty() {
            return Ok(BeforeAgentStartPatch::default());
        }
        if let Some(state) = &event.prompt_state {
            if state.is_explicitly_forced() {
                return Ok(BeforeAgentStartPatch::default());
            }
            return Ok(BeforeAgentStartPatch {
                prompt_state: Some(state.with_transient_suffix(addition)),
                prompt_contributions,
                ..BeforeAgentStartPatch::default()
            });
        }
        Ok(BeforeAgentStartPatch {
            prompt_state: None,
            prompt_contributions,
            system_prompt: Some(format!("{}\n\n{addition}", event.system_prompt)),
            messages: Vec::new(),
        })
    }

    async fn tool_call(
        &self,
        context: AgentPluginContext,
        event: ToolCallEvent,
    ) -> Result<ToolCallPatch, PluginError> {
        if event.tool_call.name == "memory"
            && context.session.execution_origin()? == pi_plugin::SessionExecutionOrigin::Subagent
        {
            return Ok(ToolCallPatch {
                arguments: None,
                block: Some(ToolCallBlock {
                    reason: "Subagents inherit memory as read-only context; durable memory changes must be performed by the parent session.".into(),
                    terminate: false,
                }),
            });
        }
        Ok(ToolCallPatch::default())
    }

    async fn tool_result(
        &self,
        context: AgentPluginContext,
        event: pi_plugin::ToolResultEvent,
    ) -> Result<pi_plugin::ToolResultPatch, PluginError> {
        let validated_args = parse_json::<serde_json::Value>(&event.validated_args)
            .map_err(|error| PluginError::Failure(error.to_string()))?;
        if !event.result.is_error
            && matches!(event.tool_call.name.as_str(), "read" | "read_file")
            && let Some(cwd) = context.cwd()
            && let Some(path) = validated_args
                .get("path")
                .and_then(serde_json::Value::as_str)
            && let Ok(path) = pi_tool_support::resolve_read_path(&cwd, path)
        {
            for target in self.skills.curator_targets(&cwd) {
                curator::observe_read(&target.root, &path);
            }
        }
        Ok(pi_plugin::ToolResultPatch::default())
    }

    async fn message_end(
        &self,
        context: AgentPluginContext,
        event: MessageEndEvent,
    ) -> Result<MessageEndPatch, PluginError> {
        let session_id = context.session.id()?;
        if matches!(event.message, pi_core::Message::User(_))
            && context.session.execution_origin()? == pi_plugin::SessionExecutionOrigin::User
        {
            let memory_active = context
                .session
                .active_tools()?
                .iter()
                .any(|t| t == "memory");
            self.review
                .record_user_turn(session_id, self.config.nudge_interval, memory_active);
        }
        self.schedule_live_index(context);
        Ok(MessageEndPatch::default())
    }

    async fn turn_end(
        &self,
        context: AgentPluginContext,
        event: TurnEndEvent,
    ) -> Result<pi_plugin::BoundaryResult, PluginError> {
        if context.session.execution_origin()? != pi_plugin::SessionExecutionOrigin::User {
            return Ok(pi_plugin::BoundaryResult::default());
        }
        let used_skill_manage = event
            .message
            .tool_calls()
            .iter()
            .any(|call| call.name == "skill_manage");
        let final_response =
            event.message.tool_calls().is_empty()
                && event.message.error_message.is_none()
                && !matches!(
                    event.message.stop_reason,
                    pi_core::StopReason::Aborted | pi_core::StopReason::Error
                )
                && event.message.content.iter().any(
                    |b| matches!(b, pi_core::ContentBlock::Text(t) if !t.text.trim().is_empty()),
                );
        self.review.record_assistant_turn(
            context.session.id()?,
            self.config.skill_nudge_interval,
            used_skill_manage,
            final_response,
        );
        Ok(pi_plugin::BoundaryResult::default())
    }

    async fn agent_settled(
        &self,
        context: AgentPluginContext,
        event: AgentSettledEvent,
    ) -> Result<(), PluginError> {
        if context.session.execution_origin()? != pi_plugin::SessionExecutionOrigin::User {
            return Ok(());
        }
        if !event.aborted && self.coordinator.has_external() {
            self.schedule_external_turn_sync(&context);
        }
        let active = context.session.active_tools()?;
        let session_id = context.session.id()?;
        let Some((memory, skills)) = self.review.take_due_review(
            &session_id,
            self.config.review_enabled,
            self.config.skill_nudge_interval,
            active.iter().any(|t| t == "skill_manage"),
        ) else {
            return Ok(());
        };
        let Some((signal, completion)) = self.review.begin_review(session_id) else {
            return Ok(());
        };
        let config = self.config.clone();
        let runs = Arc::clone(&self.runs);
        tokio::spawn(async move {
            let _completion = completion;
            let result = transport::run_review(
                &context.session,
                &context.models,
                &config,
                runs,
                &transport::review_prompt(memory, skills),
                signal,
                Duration::from_secs(120),
            )
            .await;
            match result {
                Ok(outcome) => {
                    for error in
                        transport::finish_review(&context.session, &context.ui, &config, &outcome)
                    {
                        context.report_hook_error("background_review", error);
                    }
                }
                Err(error) => {
                    context.report_hook_error("background_review", error);
                }
            }
        });
        Ok(())
    }

    async fn session_start(
        &self,
        context: &SessionPluginContext,
        _event: &SessionStartEvent,
    ) -> Result<(), PluginError> {
        if !self.config_warning_emitted.swap(true, Ordering::Relaxed)
            && let Some(warning) = self.config.consolidation_timeout_warning()
        {
            let _ = context.ui.notify(NoticeLevel::Warning, warning);
        }
        let cwd = context
            .require_cwd()
            .map_err(|error| PluginError::Failure(error.to_string()))?;
        self.skills.bind_project(&cwd);
        self.core_memory.start_session().map_err(session_error)?;
        sync_markdown_memories(&self.core_memory, &self.index).map_err(session_error)?;
        if self.coordinator.has_external() {
            let init = ProviderInitContext {
                session_id: context.identity().id.clone(),
                cwd: cwd.clone(),
                agent_dir: self.core_memory.agent_dir().to_path_buf(),
                is_subagent: context.session.execution_origin()?
                    == pi_plugin::SessionExecutionOrigin::Subagent,
            };
            if let Some(warning) = self.coordinator.on_session_start(&init).await {
                let _ = context.ui.notify(NoticeLevel::Warning, warning);
            }
        }
        if self.config.curator.enabled
            && context.session.execution_origin()? == pi_plugin::SessionExecutionOrigin::User
        {
            let mut worker = self
                .curator_worker
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if worker.is_none() {
                *worker = Some(curator::start_worker(
                    self.skills.curator_targets(&cwd),
                    self.config.clone(),
                    self.runs.clone(),
                    context.clone(),
                ));
            }
        }
        let user_turn_count = context
            .session
            .snapshot()
            .map(|snapshot| {
                snapshot
                    .branch()
                    .iter()
                    .filter(|entry| {
                        parse_json::<serde_json::Value>(entry.raw())
                            .ok()
                            .as_ref()
                            .and_then(|entry| entry.get("message"))
                            .and_then(|m| m.get("role"))
                            .and_then(serde_json::Value::as_str)
                            == Some("user")
                    })
                    .count() as u64
            })
            .unwrap_or(0);
        self.review.hydrate_session(
            context.identity().id.clone(),
            user_turn_count,
            self.config.nudge_interval,
        );
        if context.session.execution_origin()? == pi_plugin::SessionExecutionOrigin::User {
            self.schedule_backfill(context);
        }
        Ok(())
    }

    async fn session_before_compact(
        &self,
        context: &SessionPluginContext,
        event: &SessionBeforeCompactEvent,
    ) -> Result<Option<pi_session::SessionBeforeCompactResult>, PluginError> {
        if let Some(worker) = self
            .curator_worker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
        {
            worker.cancel_run();
        }
        tokio::join!(
            self.review.cancel_review(&context.identity().id),
            stop_background_task(&self.live_index, Duration::from_secs(5)),
            stop_background_task(&self.backfill, Duration::from_secs(5)),
            stop_background_task(&self.external_sync, Duration::from_secs(5)),
        );
        if self.coordinator.has_external()
            && let Ok(snapshot) = context.session.snapshot()
        {
            let recent_messages = recent_messages_for_pre_compress(&snapshot);
            let payload = PreCompressPayload {
                session_id: context.identity().id.clone(),
                cwd: context.cwd().unwrap_or_default(),
                message_count: snapshot.branch().len(),
                recent_messages,
            };
            if let Some(warning) = self.coordinator.on_pre_compress(&payload).await {
                let _ = context.ui.notify(NoticeLevel::Warning, warning);
            }
        }
        if self.config.flush_on_compact
            && context.session.execution_origin().map_err(session_error)?
                == pi_plugin::SessionExecutionOrigin::User
        {
            let user_turns = self.review.user_turns(&context.identity().id);
            if let Ok(snapshot) = context.session.snapshot() {
                flush::flush_if_due(
                    context,
                    &snapshot,
                    Arc::clone(&self.runs),
                    &self.config,
                    user_turns,
                    Some(event.signal.clone()),
                    Duration::from_secs(30),
                )
                .await;
            }
        }
        Ok(None)
    }

    async fn session_shutdown(
        &self,
        context: &SessionPluginContext,
        event: &SessionShutdownEvent,
    ) -> Result<(), PluginError> {
        let worker = self
            .curator_worker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(worker) = worker {
            worker.shutdown().await;
        }
        tokio::join!(
            self.review.cancel_review(&context.identity().id),
            stop_background_task(&self.live_index, Duration::from_secs(5)),
            stop_background_task(&self.backfill, Duration::from_secs(5)),
            stop_background_task(&self.external_sync, Duration::from_secs(5)),
        );
        if self.coordinator.has_external() {
            let reason = match event.reason {
                SessionShutdownReason::Quit => "quit",
                SessionShutdownReason::Reload => "reload",
                SessionShutdownReason::New => "new",
                SessionShutdownReason::Resume => "resume",
                SessionShutdownReason::Fork => "fork",
            };
            let payload = SessionEndPayload {
                session_id: context.identity().id.clone(),
                cwd: context.cwd().unwrap_or_default(),
                reason: reason.to_string(),
            };
            let _ = self.coordinator.on_session_end(&payload).await;
        }
        if self.config.flush_on_shutdown
            && event.reason != SessionShutdownReason::Reload
            && context.session.execution_origin().map_err(session_error)?
                == pi_plugin::SessionExecutionOrigin::User
        {
            let user_turns = self.review.user_turns(&context.identity().id);
            if let Ok(snapshot) = context.session.snapshot() {
                flush::flush_if_due(
                    context,
                    &snapshot,
                    Arc::clone(&self.runs),
                    &self.config,
                    user_turns,
                    None,
                    Duration::from_secs(10),
                )
                .await;
            }
        }
        if let Ok(snapshot) = context.session.snapshot() {
            let _ = self.index.index_snapshot(&snapshot);
        }
        let _ = self.index.checkpoint();
        self.review.remove_session(&context.identity().id);
        self.foreground_runs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|_, run| run.session_id.as_deref() != Some(context.identity().id.as_str()));
        Ok(())
    }
}

impl HermesMemoryPlugin {
    fn schedule_external_turn_sync(&self, context: &AgentPluginContext) {
        let Ok(session_id) = context.session.id() else {
            return;
        };
        let Ok(snapshot) = context.session.snapshot() else {
            return;
        };
        let Some((user_message, assistant_message)) = latest_turn_pair(&snapshot) else {
            return;
        };
        let payload = TurnSyncPayload {
            session_id,
            user_message,
            assistant_message,
            cwd: context.cwd().unwrap_or_default(),
        };
        let coordinator = Arc::clone(&self.coordinator);
        let context = context.clone();
        let (abort, signal) = AbortHandle::new();
        let spawned = tokio::spawn(async move {
            let warning = tokio::select! {
                outcome = coordinator.sync_turn(&payload) => outcome,
                () = signal.wait() => None,
            };
            if let Some(warning) = warning {
                context.report_hook_error("external_memory_sync", warning);
            }
        });
        let mut slot = self
            .external_sync
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(previous) = slot.replace(BackgroundTask {
            abort,
            task: spawned,
        }) {
            previous.abort.abort();
        }
    }

    fn schedule_live_index(&self, context: AgentPluginContext) {
        let mut task = self
            .live_index
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if task.as_ref().is_some_and(|task| !task.task.is_finished()) {
            return;
        }
        let (abort, signal) = AbortHandle::new();
        let run_signal = context.signal().clone();
        let index = Arc::clone(&self.index);
        let spawned = tokio::spawn(async move {
            tokio::select! {
                () = tokio::time::sleep(Duration::from_millis(50)) => {}
                () = signal.wait() => return,
                () = run_signal.wait() => return,
            }
            let snapshot = match context.session.snapshot() {
                Ok(snapshot) => snapshot,
                Err(error) => {
                    context.report_hook_error("live_session_index", error.to_string());
                    return;
                }
            };
            let cancellation = [signal, run_signal];
            let result = tokio::task::spawn_blocking(move || {
                index.index_snapshot_cancellable(&snapshot, &cancellation)
            })
            .await;
            match result {
                Ok(Ok(_)) | Ok(Err(StoreError::Aborted)) => {}
                Ok(Err(error)) => {
                    context.report_hook_error("live_session_index", error.to_string());
                }
                Err(error) => {
                    context.report_hook_error("live_session_index", error.to_string());
                }
            }
        });
        *task = Some(BackgroundTask {
            abort,
            task: spawned,
        });
    }

    fn schedule_backfill(&self, context: &SessionPluginContext) {
        let mut slot = self
            .backfill
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if slot.as_ref().is_some_and(|task| !task.task.is_finished()) {
            return;
        }
        let (abort, signal) = AbortHandle::new();
        let index = Arc::clone(&self.index);
        let ui = context.ui.clone();
        let spawned = tokio::spawn(async move {
            let result = tokio::task::spawn_blocking(move || {
                signal.check().map_err(|_| StoreError::Aborted)?;
                if !index.needs_backfill_cancellable(std::slice::from_ref(&signal))? {
                    return Ok(None);
                }
                index
                    .backfill_sessions_cancellable(Some(50), &[signal])
                    .map(Some)
            })
            .await;
            match result {
                Ok(Ok(None)) | Ok(Err(StoreError::Aborted)) => {}
                Ok(Ok(Some(result))) => {
                    let level = if result.errors.is_empty() && !result.reached_limit {
                        NoticeLevel::Info
                    } else {
                        NoticeLevel::Warning
                    };
                    let error_suffix = if result.errors.is_empty() {
                        String::new()
                    } else {
                        format!(
                            " ({} file error{})",
                            result.errors.len(),
                            if result.errors.len() == 1 { "" } else { "s" }
                        )
                    };
                    let limit_suffix = if result.reached_limit {
                        " (startup limit reached)"
                    } else {
                        ""
                    };
                    let _ = ui.notify(
                        level,
                        format!(
                            "🧠 Session backfill complete: {} indexed, {} skipped, {} messages{error_suffix}{limit_suffix}.",
                            result.sessions_indexed,
                            result.sessions_skipped,
                            result.messages_indexed,
                        ),
                    );
                }
                Ok(Err(error)) => {
                    let _ = ui.notify(
                        NoticeLevel::Warning,
                        format!("⚠️ Session backfill failed: {error}"),
                    );
                }
                Err(error) => {
                    let _ = ui.notify(
                        NoticeLevel::Warning,
                        format!("⚠️ Session backfill failed: {error}"),
                    );
                }
            }
        });
        *slot = Some(BackgroundTask {
            abort,
            task: spawned,
        });
    }
}

pub(crate) fn hook_error(
    plugin: &impl Plugin,
    hook: &'static str,
    error: impl std::fmt::Display,
) -> PluginError {
    PluginError::Hook {
        source_path: None,
        plugin_id: Plugin::id(plugin),
        hook,
        message: error.to_string(),
    }
}

async fn stop_background_task(slot: &Mutex<Option<BackgroundTask>>, timeout: Duration) {
    let task = slot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    if let Some(task) = task {
        task.abort.abort();
        let mut handle = task.task;
        if tokio::time::timeout(timeout, &mut handle).await.is_err() {
            handle.abort();
        }
    }
}

fn latest_user_prompt(messages: &[pi_core::Message]) -> Option<String> {
    messages.iter().rev().find_map(|message| match message {
        pi_core::Message::User(user) => {
            let text = user
                .content
                .iter()
                .filter_map(|block| match block {
                    pi_core::ContentBlock::Text(t) => Some(t.text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n")
                .trim()
                .to_string();
            (!text.is_empty()).then_some(text)
        }
        _ => None,
    })
}

fn latest_turn_pair(snapshot: &pi_plugin::SessionSnapshot) -> Option<(String, String)> {
    let mut assistant = None;
    let mut user = None;
    for entry in snapshot.branch().iter().rev() {
        let Ok(raw) = parse_json::<serde_json::Value>(entry.raw()) else {
            continue;
        };
        let Some(message_val) = raw.get("message") else {
            continue;
        };
        let Ok(message) = serde_json::from_value::<pi_core::Message>(message_val.clone()) else {
            continue;
        };
        match message {
            pi_core::Message::Assistant(msg) if assistant.is_none() => {
                let text = msg
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        pi_core::ContentBlock::Text(t) => Some(t.text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
                    .trim()
                    .to_string();
                if !text.is_empty() {
                    assistant = Some(text);
                }
            }
            pi_core::Message::User(msg) if assistant.is_some() && user.is_none() => {
                let text = msg
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        pi_core::ContentBlock::Text(t) => Some(t.text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
                    .trim()
                    .to_string();
                if !text.is_empty() {
                    user = Some(text);
                    break;
                }
            }
            _ => {}
        }
    }
    Some((user?, assistant?))
}

fn recent_messages_for_pre_compress(snapshot: &pi_plugin::SessionSnapshot) -> Vec<String> {
    let mut lines = Vec::new();
    for entry in snapshot.branch().iter().rev().take(20) {
        let Ok(raw) = parse_json::<serde_json::Value>(entry.raw()) else {
            continue;
        };
        let Some(message_val) = raw.get("message") else {
            continue;
        };
        let Ok(message) = serde_json::from_value::<pi_core::Message>(message_val.clone()) else {
            continue;
        };
        let (role, blocks) = match &message {
            pi_core::Message::User(m) => ("user", m.content.as_slice()),
            pi_core::Message::Assistant(m) => ("assistant", m.content.as_slice()),
            _ => continue,
        };
        let text = blocks
            .iter()
            .filter_map(|block| match block {
                pi_core::ContentBlock::Text(t) => Some(t.text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
            .trim()
            .to_string();
        if !text.is_empty() {
            lines.push(format!("{role}: {text}"));
        }
    }
    lines.reverse();
    lines
}

fn session_error(error: impl std::fmt::Display) -> PluginError {
    PluginError::Failure(error.to_string())
}

#[cfg(test)]
mod tests;
