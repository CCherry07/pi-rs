use std::fs;
use std::io::ErrorKind;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::{Arc, RwLock};

use pi::session::{PromptOutcome, SessionInput};
use pi_coding::jsonl_session_options;
use pi_core::{AssistantMessage, Message, StopReason};
use pi_daemon_kernel::{
    AccessProfile, DREAM_JOB_ID, DREAM_SESSION_FILENAME, DaemonDreamReport, DaemonError,
    DaemonHomeMemory, DreamOutcomeStatus, DreamingState, OwnerPermissionMode, RunOutboxContext,
    TIMER_PRINCIPAL_ID, collect_incremental_transcripts, dream_thread_key,
};
use pi_plugin::channel::{ChannelPrincipal, InboundEnvelope, InboundKind};
use pi_workspace::{CreateSessionOptionsWorkspaceExt, WorkspaceSpec};

use super::DaemonSessionRunner;
use super::host_impl::extract_assistant_text;
use super::workspace_tool::{DaemonSessionState, DaemonWorkspaceState};

impl DaemonSessionRunner {
    /// Loads the persisted [`DreamingState`] row from `state.db`.
    pub fn dreaming_state(&self) -> Result<Option<DreamingState>, DaemonError> {
        self.dreaming_scheduler.load_state().map(Some)
    }

    /// Evaluates whether automatic background Dreaming should launch now (`0` LLM tokens).
    pub fn should_run_idle_dream(
        &self,
        now_ms: i64,
        active_runs: usize,
        last_ordinary_activity_ms: i64,
    ) -> Result<bool, DaemonError> {
        if active_runs > 0 || self.active_ordinary_claims.load(Ordering::Acquire) > 0 {
            return Ok(false);
        }
        let Ok(_dream_guard) = self.dream_lock.try_lock() else {
            return Ok(false);
        };
        self.dreaming_scheduler
            .poll_automatic_due(now_ms, 0, last_ordinary_activity_ms)
    }

    /// Runs an automatic idle Dreaming check under `dream_lock`, re-verifying all automatic
    /// idle predicates (`enabled`, `active_runs == 0`, `active_ordinary_claims == 0`, inbox empty,
    /// `cooldown_until_ms`, `interval_ms`, `min_idle_ms`) before launching a maintenance turn.
    pub async fn poll_idle_dream(
        &self,
        now_ms: i64,
        active_runs: usize,
        last_ordinary_activity_ms: i64,
    ) -> Result<Option<DaemonDreamReport>, DaemonError> {
        if active_runs > 0 || self.active_ordinary_claims.load(Ordering::Acquire) > 0 {
            return Ok(None);
        }
        let dream_guard = self.dream_lock.lock().await;
        if active_runs > 0 || self.active_ordinary_claims.load(Ordering::Acquire) > 0 {
            return Ok(None);
        }
        if !self.dreaming_scheduler.poll_automatic_due(
            now_ms,
            active_runs,
            last_ordinary_activity_ms,
        )? {
            return Ok(None);
        }
        self.run_dream_locked(false, now_ms, &dream_guard)
            .await
            .map(Some)
    }

    /// Executes a serialized single-turn Dreaming memory consolidation pass on a fresh
    /// `<sessions_dir>/dreaming.jsonl` log.
    ///
    /// When `force` is `false`, returns [`DreamOutcomeStatus::SkippedNoActivity`] at `0` LLM calls
    /// if no non-Dreaming `.jsonl` session has new user/assistant activity since
    /// `last_reviewed_mtime_ms`. When `force` is `true`, inspects existing `index.md` and `notes/`
    /// even with zero new session activity.
    pub async fn run_dream(
        &self,
        force: bool,
        now_ms: i64,
    ) -> Result<DaemonDreamReport, DaemonError> {
        let dream_guard = self.dream_lock.lock().await;
        self.run_dream_locked(force, now_ms, &dream_guard).await
    }

    async fn run_dream_locked(
        &self,
        force: bool,
        now_ms: i64,
        _dream_guard: &tokio::sync::MutexGuard<'_, ()>,
    ) -> Result<DaemonDreamReport, DaemonError> {
        let cfg = self.dreaming_config();
        let state = self.dreaming_scheduler.load_state()?;

        let delta = collect_incremental_transcripts(
            &self.sessions_dir,
            state.last_reviewed_mtime_ms,
            cfg.max_transcript_excerpt_bytes,
        )?;
        if !force && delta.is_none() {
            return Ok(DaemonDreamReport {
                status: DreamOutcomeStatus::SkippedNoActivity,
                session_id: None,
                reviewed_sessions: 0,
                pruned_checkpoints: 0,
                summary: None,
                state,
            });
        }

        let (reviewed_sessions, target_reviewed_mtime_ms, excerpt) = match delta {
            Some(found) => (found.session_count, found.max_mtime_ms, Some(found.excerpt)),
            None => (0, state.last_reviewed_mtime_ms, None),
        };

        let prompt =
            build_dreaming_prompt(&self.home_memory, reviewed_sessions, excerpt.as_deref());

        let dream_thread = dream_thread_key();
        self.remove_previous_dream_files(&dream_thread)?;
        let dream_jsonl_path = self.sessions_dir.join(DREAM_SESSION_FILENAME);

        let access_profile = AccessProfile::Owner {
            in_isolated_worktree: false,
            allowlisted_build_commands: Vec::new(),
            is_background_wake: true,
        };
        let dream_envelope = InboundEnvelope::new(
            dream_thread.clone(),
            ChannelPrincipal::new(TIMER_PRINCIPAL_ID).with_verified_owner(true),
            InboundKind::TimerWake {
                job_id: DREAM_JOB_ID.to_owned(),
                job_name: "dreaming".to_owned(),
                prompt: prompt.clone(),
                workspace_hint: None,
                chain_depth: 0,
            },
        );
        let run_ctx = RunOutboxContext::for_inbound(&dream_envelope)
            .with_now_ms(now_ms)
            .with_allowed_attachment_roots(vec![
                self.home_dir.clone(),
                self.base_config
                    .agent_dir
                    .join("daemon")
                    .join("attachments"),
                std::env::temp_dir(),
            ])
            .with_agent_dir(self.base_config.agent_dir.clone())
            .with_active_cwd(self.home_dir.clone());

        let initial_ws_state = DaemonWorkspaceState {
            workspace_name: None,
            mode: None,
            snapshot: WorkspaceSpec::from_cwd(&self.home_dir).snapshot(),
            confine_to_roots: false,
            worktree: None,
            workspace_instructions: None,
            context_files: Vec::new(),
        };
        let session_state = Arc::new(DaemonSessionState::new(
            self.base_config.agent_dir.clone(),
            self.home_memory.clone(),
            self.project_trust.clone(),
            false,
            initial_ws_state,
            access_profile,
            Vec::new(),
            None,
        ));
        session_state.set_run_context(Some(run_ctx), 0);

        // Spec §5.3.4: Dreaming always executes under `Auto` permissions (even if the owner set
        // `Plan` mode for interactive prompts) while `is_background_wake = true` keeps
        // `instructions.md` constitutionally hard-denied and `index.md` / `notes/**` write-exempt.
        let mut dream_perm_config = self.permission_config();
        dream_perm_config.mode = OwnerPermissionMode::Auto;
        let dream_perm_shared = Arc::new(RwLock::new(dream_perm_config));

        let overlay = self.build_generation_overlay_with_permission_config(
            dream_thread,
            Arc::clone(&session_state),
            true,
            Some(dream_perm_shared),
        );
        let create_opts = jsonl_session_options(&dream_jsonl_path)
            .overlay(overlay)
            .with_cwd(&self.home_dir)
            .map_err(|err| DaemonError::InvalidInput(err.to_string()))?;

        let session = match self.owner_manager.create_session(create_opts).await {
            Ok(session) => session,
            Err(err) => {
                let err_msg = format!("failed creating dreaming session: {err}");
                let next_state =
                    self.dreaming_scheduler
                        .record_failed(now_ms, None, Some(&err_msg))?;
                return Ok(DaemonDreamReport {
                    status: DreamOutcomeStatus::Failed,
                    session_id: None,
                    reviewed_sessions,
                    pruned_checkpoints: 0,
                    summary: Some(err_msg),
                    state: next_state,
                });
            }
        };

        let session_id = session.id();
        session_state.set_session_id_hint(session_id.clone());

        let prompt_result = session.current().prompt(SessionInput::new(prompt)).await;
        session_state.set_run_context(None, 0);
        let _ = self.owner_manager.close_session(&session).await;

        let outcome = match prompt_result {
            Ok(outcome) => outcome,
            Err(err) => {
                let err_msg = format!("dreaming session failed: {err}");
                let next_state = self.dreaming_scheduler.record_failed(
                    now_ms,
                    Some(&session_id),
                    Some(&err_msg),
                )?;
                return Ok(DaemonDreamReport {
                    status: DreamOutcomeStatus::Failed,
                    session_id: Some(session_id),
                    reviewed_sessions,
                    pruned_checkpoints: 0,
                    summary: Some(err_msg),
                    state: next_state,
                });
            }
        };

        if let Some(budget_reason) = extract_budget_abort_reason(&outcome) {
            let next_state = self.dreaming_scheduler.record_skipped_budget(now_ms)?;
            return Ok(DaemonDreamReport {
                status: DreamOutcomeStatus::SkippedBudget,
                session_id: Some(session_id),
                reviewed_sessions,
                pruned_checkpoints: 0,
                summary: Some(budget_reason),
                state: next_state,
            });
        }

        if let Some(failure_reason) = extract_dream_failure_reason(&outcome) {
            let next_state = self.dreaming_scheduler.record_failed(
                now_ms,
                Some(&session_id),
                Some(&failure_reason),
            )?;
            return Ok(DaemonDreamReport {
                status: DreamOutcomeStatus::Failed,
                session_id: Some(session_id),
                reviewed_sessions,
                pruned_checkpoints: 0,
                summary: Some(failure_reason),
                state: next_state,
            });
        }

        let pruned_checkpoints = self.dreaming_scheduler.prune_stale_checkpoints(now_ms)?;
        let summary = extract_assistant_text(&outcome, false);
        let next_state = self.dreaming_scheduler.record_completed(
            now_ms,
            &session_id,
            target_reviewed_mtime_ms,
            summary.as_deref(),
        )?;

        Ok(DaemonDreamReport {
            status: DreamOutcomeStatus::Completed,
            session_id: Some(session_id),
            reviewed_sessions,
            pruned_checkpoints,
            summary,
            state: next_state,
        })
    }

    fn remove_previous_dream_files(
        &self,
        dream_thread: &pi_plugin::channel::ThreadKey,
    ) -> Result<(), DaemonError> {
        let dream_jsonl_path = self.sessions_dir.join(DREAM_SESSION_FILENAME);
        remove_regular_file_or_reject_symlink(&dream_jsonl_path, "dreaming session file")?;
        for stray in [
            self.sessions_dir.join("dreaming.thread.json"),
            self.sessions_dir.join("dreaming.workspace.json"),
            self.thread_binding_path_for_thread(dream_thread),
            self.workspace_sidecar_path_for_thread(dream_thread),
        ] {
            let _ = remove_regular_file_or_reject_symlink(&stray, "dreaming sidecar");
        }
        Ok(())
    }
}

fn remove_regular_file_or_reject_symlink(path: &Path, label: &str) -> Result<(), DaemonError> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(DaemonError::InsecurePath(format!(
                    "{label} {} must not be a symlink",
                    path.display()
                )));
            }
            if meta.is_file() {
                fs::remove_file(path)?;
            }
            Ok(())
        }
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => Err(DaemonError::Io(err)),
    }
}

fn build_dreaming_prompt(
    home_memory: &DaemonHomeMemory,
    reviewed_sessions: usize,
    excerpt: Option<&str>,
) -> String {
    let index_path = home_memory.index_path();
    let notes_dir = home_memory.notes_dir();

    let mut prompt = format!(
        "Background Dreaming memory consolidation pass (single maintenance turn).\n\
         \n\
         Paths:\n\
         - Index file: `{}`\n\
         - Topic notes directory: `{}`\n\
         \n\
         Maintenance instructions:\n\
         1. Read `{}` and inspect relevant existing topic files under `{}` using `read`, `ls`, `find`, or `grep`.\n\
         2. Consolidate durable facts, runbooks, debugging conclusions, and architectural insights from the incremental transcripts below into `{}/<topic>.md`.\n\
         3. Update existing topic notes in place instead of appending raw chronological logs; remove or correct superseded facts.\n\
         4. Keep `{}` concise (<= 4 KB, one line per topic note pointing to `notes/<topic>.md`).\n\
         5. Do NOT modify `instructions.md`.\n\
         6. Finish silently with a concise maintenance summary without attempting external notifications.\n\
         \n\
         Deterministic pre-pass summary:\n\
         - Incremental sessions included: {reviewed_sessions}",
        index_path.display(),
        notes_dir.display(),
        index_path.display(),
        notes_dir.display(),
        notes_dir.display(),
        index_path.display(),
    );

    if let Some(excerpt_text) = excerpt.filter(|s| !s.trim().is_empty()) {
        prompt.push_str("\n\n## Incremental Session Transcripts\n\n");
        prompt.push_str(excerpt_text);
    } else {
        prompt.push_str(
            "\n\n## Incremental Session Transcripts\n\n\
             (No new ordinary sessions since the last Dreaming pass; manual forced inspection of existing `index.md` and `notes/`.)",
        );
    }

    prompt
}

fn last_assistant_message(outcome: &PromptOutcome) -> Option<&AssistantMessage> {
    let PromptOutcome::Agent(agent_outcome) = outcome else {
        return None;
    };
    agent_outcome
        .new_messages
        .iter()
        .rev()
        .find_map(|msg| match msg {
            Message::Assistant(assistant) => Some(assistant.as_ref()),
            _ => None,
        })
}

fn extract_budget_abort_reason(outcome: &PromptOutcome) -> Option<String> {
    let assistant = last_assistant_message(outcome)?;
    if assistant.stop_reason != StopReason::Aborted {
        return None;
    }
    let msg = assistant.error_message.as_deref()?;
    (msg.contains("Budget limit reached") || msg.contains("Budget gate blocked"))
        .then(|| msg.to_owned())
}

fn extract_dream_failure_reason(outcome: &PromptOutcome) -> Option<String> {
    let assistant = last_assistant_message(outcome)?;
    match assistant.stop_reason {
        StopReason::Aborted => Some(
            assistant
                .error_message
                .clone()
                .unwrap_or_else(|| "dreaming run aborted".to_owned()),
        ),
        StopReason::Error => Some(
            assistant
                .error_message
                .clone()
                .unwrap_or_else(|| "dreaming provider error".to_owned()),
        ),
        _ => None,
    }
}
