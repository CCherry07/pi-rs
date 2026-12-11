use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::UNIX_EPOCH;

use async_trait::async_trait;
use pi::session::{
    AgentSessionEvent, PromptOutcome, SessionInput, SessionObservation, SessionUpdate,
};
use pi_core::{AgentEvent, ContentBlock, ImageContent, Message, StopReason, StreamEvent};
use pi_daemon_kernel::{
    AccessProfile, DREAM_SESSION_FILENAME, DaemonDreamReport, DaemonError, DaemonHandoffReport,
    DaemonLiveEvent, DaemonSessionHost, DaemonSessionSnapshot, DaemonSessionSummary,
    DaemonWorktreeInfo, DreamingState, FinalizeRunOutcome, HostClaimOutcome, InboxClaim,
    LiveEventSink, RunOutboxContext, SessionLeaseRelease, TIMER_CHANNEL_ID, TaskCheckpoint,
    TimerRunOutcome, effective_chain_depth_for_claim, is_dream_thread,
    resume_prompt_for_approval_resolution,
};
use pi_plugin::channel::{ControlAction, InboundKind, ThreadKey};
use tokio::sync::oneshot;

use super::wakeup_prompt::{
    is_background_timer_or_alert_claim, render_coalesced_alerts, render_inbound_envelope,
};
use super::workspace_tool::read_persisted_workspace_state;
use super::worktrees::ManagedWorktree;
use super::{DaemonClaimOutcome, DaemonSessionRunner, PersistedThreadBinding};

const SYNTHETIC_CLOCK_CEILING_MS: i64 = 1_000_000_000_000;

struct LiveObserverGuard {
    stop_tx: Option<oneshot::Sender<()>>,
    handle: tokio::task::JoinHandle<()>,
}

impl LiveObserverGuard {
    async fn finish(mut self) {
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.send(());
        }
        let _ = self.handle.await;
    }
}

fn spawn_live_event_forwarder(
    mut observation: SessionObservation,
    session_id: String,
    sink: LiveEventSink,
) -> LiveObserverGuard {
    let (stop_tx, mut stop_rx) = oneshot::channel::<()>();
    let handle = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = &mut stop_rx => {
                    break;
                }
                maybe_update = observation.recv() => {
                    let Some(update) = maybe_update else {
                        break;
                    };
                    if let SessionUpdate::Event { event, .. } = update {
                        forward_session_event(&session_id, event, &sink);
                    }
                }
            }
        }
    });
    LiveObserverGuard {
        stop_tx: Some(stop_tx),
        handle,
    }
}

fn forward_session_event(session_id: &str, event: AgentSessionEvent, sink: &LiveEventSink) {
    let AgentSessionEvent::Agent(agent_event) = event else {
        return;
    };
    match *agent_event {
        AgentEvent::MessageUpdate { update, .. } => match update.as_ref() {
            StreamEvent::TextDelta { delta, .. } if !delta.is_empty() => {
                sink(DaemonLiveEvent::TextDelta {
                    session_id: session_id.to_owned(),
                    delta: delta.clone(),
                });
            }
            StreamEvent::ThinkingStart { .. } => {
                sink(DaemonLiveEvent::ThinkingDelta {
                    session_id: session_id.to_owned(),
                    delta: String::new(),
                });
            }
            StreamEvent::ThinkingDelta { delta, .. } if !delta.is_empty() => {
                sink(DaemonLiveEvent::ThinkingDelta {
                    session_id: session_id.to_owned(),
                    delta: delta.clone(),
                });
            }
            _ => {}
        },
        AgentEvent::MessageEnd { message } => {
            sink(DaemonLiveEvent::MessageAdded {
                session_id: session_id.to_owned(),
                message: Box::new(message),
            });
        }
        AgentEvent::ToolExecutionStart {
            tool_call_id,
            tool_name,
            args,
        } => {
            sink(DaemonLiveEvent::ToolStart {
                session_id: session_id.to_owned(),
                tool_call_id: tool_call_id.to_string(),
                tool_name,
                args_json: args.get().to_owned(),
            });
        }
        AgentEvent::ToolExecutionEnd {
            tool_call_id,
            tool_name,
            result,
            is_error,
            ..
        } => {
            let mut preview = String::new();
            for block in &result.content {
                if let ContentBlock::Text(text) = block {
                    if !preview.is_empty() {
                        preview.push('\n');
                    }
                    preview.push_str(&text.text);
                }
            }
            if preview.chars().count() > 400 {
                preview = format!("{}...", preview.chars().take(400).collect::<String>());
            }
            sink(DaemonLiveEvent::ToolEnd {
                session_id: session_id.to_owned(),
                tool_call_id: tool_call_id.to_string(),
                tool_name,
                output_preview: preview,
                is_error,
            });
        }
        _ => {}
    }
}

fn to_worktree_info(wt: ManagedWorktree) -> DaemonWorktreeInfo {
    DaemonWorktreeInfo {
        workspace_name: wt.workspace_name,
        session_id: wt.session_id,
        short_session_id: wt.short_session_id,
        repo_root: wt.repo_root,
        worktree_path: wt.worktree_path,
        branch: wt.branch,
        base_ref: wt.base_ref,
        base_commit: wt.base_commit,
        created_at_ms: wt.created_at_ms,
        last_accessed_at_ms: wt.last_accessed_at_ms,
    }
}

fn file_mtime_ms(path: &Path) -> Option<i64> {
    let modified = fs::metadata(path).ok()?.modified().ok()?;
    let dur = modified.duration_since(UNIX_EPOCH).ok()?;
    i64::try_from(dur.as_millis()).ok()
}

fn extract_run_finish_error(outcome: &PromptOutcome) -> Option<String> {
    let PromptOutcome::Agent(agent_outcome) = outcome else {
        return None;
    };
    let assistant = agent_outcome
        .new_messages
        .iter()
        .rev()
        .find_map(|msg| match msg {
            Message::Assistant(assistant) => Some(assistant),
            _ => None,
        })?;
    match assistant.stop_reason {
        StopReason::Aborted => Some("run interrupted".to_owned()),
        StopReason::Error => Some(
            assistant
                .error_message
                .clone()
                .unwrap_or_else(|| "provider error".to_owned()),
        ),
        _ => None,
    }
}

pub(super) fn extract_assistant_text(
    outcome: &PromptOutcome,
    deferred_for_approval: bool,
) -> Option<String> {
    if deferred_for_approval {
        return None;
    }
    let PromptOutcome::Agent(agent_outcome) = outcome else {
        return None;
    };
    let assistant = agent_outcome
        .new_messages
        .iter()
        .rev()
        .find_map(|msg| match msg {
            Message::Assistant(assistant) => Some(assistant),
            _ => None,
        })?;
    let text = assistant
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn resolve_claim_now_ms(claim_ts_ms: i64) -> i64 {
    if claim_ts_ms > 0 && claim_ts_ms < SYNTHETIC_CLOCK_CEILING_MS {
        claim_ts_ms
    } else {
        pi_utils::time::unix_timestamp_ms().max(claim_ts_ms)
    }
}

fn advance_claim_now_ms(start_now_ms: i64) -> i64 {
    if start_now_ms > 0 && start_now_ms < SYNTHETIC_CLOCK_CEILING_MS {
        start_now_ms
    } else {
        pi_utils::time::unix_timestamp_ms().max(start_now_ms)
    }
}

struct ActiveClaimGuard {
    counter: Option<Arc<AtomicUsize>>,
}

impl ActiveClaimGuard {
    fn acquire(counter: &Arc<AtomicUsize>, track: bool) -> Self {
        if track {
            counter.fetch_add(1, Ordering::AcqRel);
            Self {
                counter: Some(Arc::clone(counter)),
            }
        } else {
            Self { counter: None }
        }
    }
}

impl Drop for ActiveClaimGuard {
    fn drop(&mut self) {
        if let Some(ref counter) = self.counter {
            counter.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

impl DaemonSessionRunner {
    /// Claims the next ready [`InboxClaim`] (if any) and executes it immediately.
    pub async fn execute_next_ready(
        &self,
        now_ms: i64,
        max_active: usize,
    ) -> Result<Option<DaemonClaimOutcome>, DaemonError> {
        let Some(claim) = self.inbox.claim_next_ready(now_ms, max_active)? else {
            return Ok(None);
        };
        self.execute_claim(claim).await.map(Some)
    }

    /// Executes a claimed [`InboxClaim`] against the thread's cached or resumed [`pi::session::PiSession`],
    /// finalizing Outbox delivery/silence, completing the Inbox lease, and settling any timer leases.
    pub async fn execute_claim(
        &self,
        claim: InboxClaim,
    ) -> Result<DaemonClaimOutcome, DaemonError> {
        let _claim_guard = ActiveClaimGuard::acquire(
            &self.active_ordinary_claims,
            !is_dream_thread(&claim.thread),
        );
        let _ = self.evict_idle_sessions().await;
        let result = self.execute_claim_inner(&claim).await;
        if let Err(ref error) = result
            && let Some(ref ticker) = self.timer_ticker
        {
            let now_ms = pi_utils::time::unix_timestamp_ms();
            let _ = ticker.settle_claim(
                &claim,
                TimerRunOutcome::failed(now_ms, None, error.to_string()),
            );
        }
        result
    }

    async fn execute_claim_inner(
        &self,
        claim: &InboxClaim,
    ) -> Result<DaemonClaimOutcome, DaemonError> {
        let now_ms = resolve_claim_now_ms(claim.claimed_at_ms);
        let chain_depth = match &self.timer_ticker {
            Some(ticker) => ticker.observe_claim_chain_depth(claim),
            None => effective_chain_depth_for_claim(claim),
        };

        // Handle pure out-of-band `Control` actions (`Interrupt` / `AdoptSession`) before booting an LLM turn.
        if claim.envelopes.len() == 1
            && let InboundKind::Control { ref action } = claim.envelopes[0].kind
        {
            match action {
                ControlAction::Interrupt => {
                    let maybe_cached = self
                        .cache
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .get(&claim.thread)
                        .cloned();
                    let (session_id, session_file, active_cwd, active_workspace) =
                        if let Some(entry) = maybe_cached {
                            entry.session.abort();
                            (
                                entry.session.id(),
                                entry.session.session_file(),
                                entry.state.active_cwd(),
                                entry.state.active_workspace_name(),
                            )
                        } else {
                            (String::new(), None, self.home_dir.clone(), None)
                        };
                    self.inbox.complete_claim(&claim.claim_id, now_ms)?;
                    return Ok(DaemonClaimOutcome {
                        claim_id: claim.claim_id.clone(),
                        thread: claim.thread.clone(),
                        session_id,
                        session_file,
                        active_cwd,
                        active_workspace,
                        assistant_text: None,
                        finalize_outcome: FinalizeRunOutcome::SilentRun,
                        diagnostics: Vec::new(),
                        deferred_for_approval: false,
                    });
                }
                ControlAction::AdoptSession { session_id } => {
                    let target_path = self.resolve_adoptable_session_path(session_id)?;
                    let adopted_id = self.adopt_session(&claim.thread, &target_path).await?;
                    self.inbox.complete_claim(&claim.claim_id, now_ms)?;
                    return Ok(DaemonClaimOutcome {
                        claim_id: claim.claim_id.clone(),
                        thread: claim.thread.clone(),
                        session_id: adopted_id,
                        session_file: Some(target_path),
                        active_cwd: self.home_dir.clone(),
                        active_workspace: None,
                        assistant_text: None,
                        finalize_outcome: FinalizeRunOutcome::SilentRun,
                        diagnostics: Vec::new(),
                        deferred_for_approval: false,
                    });
                }
                ControlAction::Steer { .. } => {}
            }
        }

        // Resolve any `ApprovalDecision` envelopes, minting `ApprovalGrant`s and locating the
        // exact target session thread (supporting both same-thread and cross-thread Owner DM approvals).
        let mut target_thread = claim.thread.clone();
        let mut target_access_profile = claim.access_profile.clone();
        let claim_reply_to_message_id = claim.envelopes.iter().rev().find_map(|env| {
            env.external_message_id
                .as_deref()
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .map(str::to_owned)
        });
        let mut run_ctx = RunOutboxContext::from_claim(claim).with_now_ms(now_ms);
        let mut prompt_sections = Vec::new();
        let mut inbound_images: Vec<ImageContent> = Vec::new();

        for envelope in &claim.envelopes {
            match &envelope.kind {
                InboundKind::ApprovalDecision {
                    approval_id,
                    decision,
                    actor_id,
                } => {
                    let resolution = self.approvals.resolve_or_load_for_claim(
                        approval_id,
                        decision.clone(),
                        actor_id,
                        &claim.event_id,
                        claim.recovered_from_crash,
                        now_ms,
                    )?;
                    if let Some(bound_thread) = self
                        .lookup_thread_for_session_id(&resolution.approval.session_id)
                        .or_else(|| resolution.approval.thread.clone())
                    {
                        target_thread = bound_thread.clone();
                        target_access_profile = AccessProfile::owner();
                        if bound_thread.channel_id == TIMER_CHANNEL_ID {
                            run_ctx = RunOutboxContext::silent_unless_actionable()
                                .with_source_thread(bound_thread)
                                .with_now_ms(now_ms);
                        } else {
                            run_ctx =
                                RunOutboxContext::conversational(bound_thread).with_now_ms(now_ms);
                        }
                    } else if claim.thread.channel_id != TIMER_CHANNEL_ID {
                        run_ctx = RunOutboxContext::conversational(claim.thread.clone())
                            .with_now_ms(now_ms);
                    }
                    if let Some(ref ws) = resolution.approval.workspace {
                        run_ctx = run_ctx.with_workspace(ws.clone());
                    }
                    prompt_sections.push(resume_prompt_for_approval_resolution(&resolution));
                }
                _ => {
                    let (rendered, mut images) = render_inbound_envelope(envelope).await;
                    prompt_sections.push(rendered);
                    inbound_images.append(&mut images);
                }
            }
        }

        if run_ctx.reply_to_message_id().is_none()
            && target_thread == claim.thread
            && let Some(ref msg_id) = claim_reply_to_message_id
        {
            run_ctx = run_ctx.with_reply_to_message_id(msg_id.clone());
        }
        run_ctx = run_ctx
            .with_allowed_attachment_roots(vec![
                self.home_dir.clone(),
                self.base_config
                    .agent_dir
                    .join("daemon")
                    .join("attachments"),
                std::env::temp_dir(),
            ])
            .with_agent_dir(self.base_config.agent_dir.clone());

        if claim.envelopes.len() > 1
            && claim
                .envelopes
                .iter()
                .all(|env| matches!(env.kind, InboundKind::Alert { .. }))
        {
            prompt_sections = vec![render_coalesced_alerts(&claim.envelopes)];
        }

        let prompt_text = prompt_sections.join("\n\n");
        let use_subagent_origin = is_background_timer_or_alert_claim(claim);

        let mut cached = self
            .acquire_session_for_thread(
                &target_thread,
                &target_access_profile,
                &run_ctx,
                chain_depth,
                use_subagent_origin,
            )
            .await?;

        run_ctx = run_ctx
            .with_allowed_attachment_roots(cached.state.allowed_attachment_roots())
            .with_agent_dir(self.base_config.agent_dir.clone());

        cached.state.set_background_wake(use_subagent_origin);
        cached
            .state
            .set_run_context(Some(run_ctx.clone()), chain_depth);
        if cached.last_target != *run_ctx.target() {
            cached
                .session
                .reload()
                .await
                .map_err(|err| DaemonError::TransientStorage(err.to_string()))?;
            cached.last_target = run_ctx.target().clone();
            self.update_cached_target(&target_thread, run_ctx.target().clone());
        }

        let session_id = cached.session.id();
        cached.state.set_session_id_hint(session_id.clone());

        let approvals_before = self.approvals.list_approvals(Some(&session_id))?.len();
        let active_live_sink = self
            .live_event_sink
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();

        let run_reply_to_message_id = run_ctx.reply_to_message_id().map(str::to_owned);
        let observer_guard = active_live_sink.as_ref().map(|sink| {
            sink(DaemonLiveEvent::RunStarted {
                session_id: session_id.clone(),
                claim_id: Some(claim.claim_id.clone()),
                thread: Some(target_thread.clone()),
                reply_to_message_id: run_reply_to_message_id.clone(),
            });
            spawn_live_event_forwarder(
                cached.session.observe(),
                session_id.clone(),
                Arc::clone(sink),
            )
        });

        let session_input = if inbound_images.is_empty() {
            SessionInput::new(prompt_text)
        } else {
            SessionInput::new(prompt_text).with_images(inbound_images)
        };
        let prompt_result = cached.session.current().prompt(session_input).await;
        if let Some(guard) = observer_guard {
            guard.finish().await;
        }

        let prompt_outcome = match prompt_result {
            Ok(outcome) => outcome,
            Err(err) => {
                let err_msg = format!("session run failed: {err}");
                if let Some(ref sink) = active_live_sink {
                    sink(DaemonLiveEvent::RunFinished {
                        session_id: session_id.clone(),
                        claim_id: Some(claim.claim_id.clone()),
                        deferred_for_approval: false,
                        error: Some(err_msg.clone()),
                    });
                }
                return Err(DaemonError::TransientStorage(err_msg));
            }
        };

        let all_approvals_after = match self.approvals.list_approvals(Some(&session_id)) {
            Ok(approvals) => approvals,
            Err(err) => {
                if let Some(ref sink) = active_live_sink {
                    sink(DaemonLiveEvent::RunFinished {
                        session_id: session_id.clone(),
                        claim_id: Some(claim.claim_id.clone()),
                        deferred_for_approval: false,
                        error: Some(err.to_string()),
                    });
                }
                return Err(err);
            }
        };
        let deferred_for_approval = all_approvals_after.len() > approvals_before;
        let finish_error = if deferred_for_approval {
            None
        } else {
            extract_run_finish_error(&prompt_outcome)
        };
        if let Some(ref sink) = active_live_sink {
            for approval in all_approvals_after.iter().skip(approvals_before) {
                sink(DaemonLiveEvent::ApprovalRequested {
                    session_id: session_id.clone(),
                    approval: Box::new(approval.clone()),
                });
            }
            sink(DaemonLiveEvent::RunFinished {
                session_id: session_id.clone(),
                claim_id: Some(claim.claim_id.clone()),
                deferred_for_approval,
                error: finish_error,
            });
        }
        if deferred_for_approval {
            // Ensure `finalize_run_output` sees the `ApprovalRequest` Outbox card even when
            // `ApprovalGatePlugin` used an earlier generation's `default_run_context`.
            if run_ctx.explicit_send_count() == 0 {
                run_ctx.record_explicit_send();
            }
            if let Some(newest_pending) = all_approvals_after.last() {
                let active_ws = cached
                    .state
                    .active_workspace_name()
                    .or_else(|| run_ctx.workspace().map(str::to_owned));
                let checkpoint = match active_ws {
                    Some(ws) => TaskCheckpoint::for_workspace(
                        ws,
                        newest_pending.summary.clone(),
                        Some(format!("owner approval {}", newest_pending.approval_id)),
                        now_ms,
                    ),
                    None => TaskCheckpoint::global(
                        newest_pending.summary.clone(),
                        Some(format!("owner approval {}", newest_pending.approval_id)),
                        now_ms,
                    ),
                };
                let _ = self.outbox.save_task_checkpoint(&checkpoint);
            }
        }

        let assistant_text = extract_assistant_text(&prompt_outcome, deferred_for_approval);
        let finalize_now_ms = advance_claim_now_ms(now_ms);
        let effective_finalize_ctx = cached
            .state
            .effective_run_context()
            .unwrap_or_else(|| run_ctx.clone());
        let finalize_outcome = self.outbox.finalize_run_output(
            &effective_finalize_ctx,
            assistant_text.as_deref(),
            finalize_now_ms,
        )?;

        cached.state.set_run_context(None, chain_depth);
        self.touch_cached_session(&target_thread, &session_id, &cached.jsonl_path);

        let diagnostics = if !cached.diagnostics_reported.swap(true, Ordering::AcqRel) {
            cached
                .session
                .current()
                .runtime_inventory()
                .diagnostics()
                .iter()
                .map(|diag| diag.message.clone())
                .collect()
        } else {
            Vec::new()
        };

        self.inbox
            .complete_claim(&claim.claim_id, finalize_now_ms)?;
        if let Some(ref ticker) = self.timer_ticker {
            ticker.settle_claim(
                claim,
                TimerRunOutcome::completed(
                    finalize_now_ms,
                    Some(session_id.clone()),
                    assistant_text.clone().unwrap_or_default(),
                ),
            )?;
        }

        Ok(DaemonClaimOutcome {
            claim_id: claim.claim_id.clone(),
            thread: target_thread,
            session_id,
            session_file: cached.session.session_file().or(Some(cached.jsonl_path)),
            active_cwd: cached.state.active_cwd(),
            active_workspace: cached.state.active_workspace_name(),
            assistant_text,
            finalize_outcome,
            diagnostics,
            deferred_for_approval,
        })
    }

    fn collect_known_sessions(
        &self,
        now_ms: i64,
    ) -> Result<Vec<DaemonSessionSummary>, DaemonError> {
        let mut by_session_id: BTreeMap<String, DaemonSessionSummary> = BTreeMap::new();
        let pending_approvals = self.approvals.list_pending_approvals(None, now_ms)?;

        // 1. Persisted `.thread.json` session bindings on disk (includes sleeping / evicted sessions).
        if let Ok(entries) = fs::read_dir(&self.sessions_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                if !file_name.ends_with(".thread.json") {
                    continue;
                }
                let Ok(raw) = fs::read_to_string(&path) else {
                    continue;
                };
                let Ok(binding) = serde_json::from_str::<PersistedThreadBinding>(&raw) else {
                    continue;
                };
                if binding.session_id.trim().is_empty()
                    || is_dream_thread(&binding.thread)
                    || binding.jsonl_path.file_name().and_then(|n| n.to_str())
                        == Some(DREAM_SESSION_FILENAME)
                {
                    continue;
                }

                let sidecar_path = self.workspace_sidecar_path_for_thread(&binding.thread);
                let persisted_ws = read_persisted_workspace_state(&sidecar_path).ok().flatten();
                let (workspace, cwd, worktree_path, branch) = match persisted_ws {
                    Some(ws) => (
                        Some(ws.workspace_name),
                        ws.active_cwd,
                        ws.worktree.as_ref().map(|wt| wt.worktree_path.clone()),
                        ws.worktree.map(|wt| wt.branch),
                    ),
                    None => (None, self.home_dir.clone(), None, None),
                };

                let updated_at_ms = file_mtime_ms(&binding.jsonl_path)
                    .or_else(|| file_mtime_ms(&path))
                    .unwrap_or(now_ms);
                let pending_count = pending_approvals
                    .iter()
                    .filter(|appr| appr.session_id == binding.session_id)
                    .count();

                by_session_id.insert(
                    binding.session_id.clone(),
                    DaemonSessionSummary {
                        session_id: binding.session_id,
                        thread: binding.thread,
                        workspace,
                        cwd,
                        worktree_path,
                        branch,
                        session_jsonl_path: binding.jsonl_path,
                        is_running: false,
                        in_memory: false,
                        pending_approvals: pending_count,
                        updated_at_ms,
                    },
                );
            }
        }

        // 2. Overlay live in-memory cached sessions.
        let cached_entries: Vec<_> = self
            .cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .cloned()
            .collect();

        for cached in cached_entries {
            if is_dream_thread(&cached.thread)
                || cached.jsonl_path.file_name().and_then(|n| n.to_str())
                    == Some(DREAM_SESSION_FILENAME)
            {
                continue;
            }
            let sid = cached.session.id();
            let ws_state = cached
                .state
                .workspace
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            let jsonl_path = cached
                .session
                .session_file()
                .unwrap_or_else(|| cached.jsonl_path.clone());
            let updated_at_ms = file_mtime_ms(&jsonl_path).unwrap_or(now_ms);
            let pending_count = pending_approvals
                .iter()
                .filter(|appr| appr.session_id == sid)
                .count();

            by_session_id.insert(
                sid.clone(),
                DaemonSessionSummary {
                    session_id: sid,
                    thread: cached.thread,
                    workspace: ws_state.workspace_name,
                    cwd: ws_state.snapshot.cwd().to_path_buf(),
                    worktree_path: ws_state
                        .worktree
                        .as_ref()
                        .map(|wt| wt.worktree_path.clone()),
                    branch: ws_state.worktree.map(|wt| wt.branch),
                    session_jsonl_path: jsonl_path,
                    is_running: !cached.session.current().is_idle(),
                    in_memory: true,
                    pending_approvals: pending_count,
                    updated_at_ms,
                },
            );
        }

        let mut list: Vec<DaemonSessionSummary> = by_session_id.into_values().collect();
        list.sort_by(|left, right| {
            right
                .updated_at_ms
                .cmp(&left.updated_at_ms)
                .then_with(|| left.session_id.cmp(&right.session_id))
        });
        Ok(list)
    }

    fn resolve_target_summary(
        &self,
        target: &str,
        now_ms: i64,
    ) -> Result<DaemonSessionSummary, DaemonError> {
        let trimmed = target.trim();
        let all = self.collect_known_sessions(now_ms)?;
        if all.is_empty() {
            return Err(DaemonError::InvalidInput(
                "no daemon sessions exist yet".to_owned(),
            ));
        }
        if trimmed.is_empty() || trimmed == "latest" {
            return Ok(all[0].clone());
        }
        if let Some(exact) = all.iter().find(|s| s.session_id == trimmed) {
            return Ok(exact.clone());
        }
        if let Some(by_thread) = all.iter().find(|s| s.thread.to_string() == trimmed) {
            return Ok(by_thread.clone());
        }
        let prefix_matches: Vec<&DaemonSessionSummary> = all
            .iter()
            .filter(|s| s.session_id.starts_with(trimmed))
            .collect();
        match prefix_matches.as_slice() {
            [single] => Ok((*single).clone()),
            [] => Err(DaemonError::InvalidInput(format!(
                "unknown daemon session target: {trimmed:?}"
            ))),
            _ => Err(DaemonError::InvalidInput(format!(
                "ambiguous daemon session prefix {trimmed:?} matches {} sessions",
                prefix_matches.len()
            ))),
        }
    }
}

#[async_trait]
impl DaemonSessionHost for DaemonSessionRunner {
    fn set_live_event_sink(&self, sink: Option<LiveEventSink>) {
        *self
            .live_event_sink
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = sink;
    }

    async fn execute_claim(&self, claim: InboxClaim) -> Result<HostClaimOutcome, DaemonError> {
        let outcome = DaemonSessionRunner::execute_claim(self, claim).await?;
        Ok(HostClaimOutcome {
            claim_id: outcome.claim_id,
            thread: outcome.thread,
            session_id: outcome.session_id,
            session_jsonl_path: outcome.session_file,
            active_cwd: outcome.active_cwd,
            active_workspace: outcome.active_workspace,
            deferred_for_approval: outcome.deferred_for_approval,
            diagnostics: outcome.diagnostics,
        })
    }

    async fn evict_idle_sessions(&self) -> usize {
        DaemonSessionRunner::evict_idle_sessions(self).await
    }

    fn active_in_memory_session_count(&self) -> usize {
        self.cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }

    fn thread_for_session(&self, session_id: &str) -> Option<ThreadKey> {
        self.lookup_thread_for_session_id(session_id)
    }

    async fn list_sessions(&self, now_ms: i64) -> Result<Vec<DaemonSessionSummary>, DaemonError> {
        self.collect_known_sessions(now_ms)
    }

    async fn session_snapshot(
        &self,
        target: &str,
        now_ms: i64,
    ) -> Result<DaemonSessionSnapshot, DaemonError> {
        let summary = self.resolve_target_summary(target, now_ms)?;
        let maybe_cached = self
            .cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&summary.thread)
            .cloned();

        let messages = if let Some(ref cached) = maybe_cached {
            Arc::unwrap_or_clone(cached.session.current().snapshot().agent.messages)
        } else if summary.session_jsonl_path.is_file() {
            let doc = pi_session_jsonl::read_jsonl(&summary.session_jsonl_path)
                .map_err(|err| DaemonError::TransientStorage(err.to_string()))?;
            doc.context()
                .map(|ctx| ctx.runtime_messages())
                .map_err(|err| DaemonError::TransientStorage(err.to_string()))?
        } else {
            Vec::new()
        };

        let pending_approvals = self
            .approvals
            .list_pending_approvals(Some(&summary.session_id), now_ms)?;

        Ok(DaemonSessionSnapshot {
            session_id: summary.session_id,
            thread: summary.thread,
            workspace: summary.workspace,
            cwd: summary.cwd,
            worktree_path: summary.worktree_path,
            branch: summary.branch,
            session_jsonl_path: summary.session_jsonl_path,
            is_running: summary.is_running,
            in_memory: summary.in_memory,
            messages,
            pending_approvals,
        })
    }

    async fn steer_or_resolve_idle_session(
        &self,
        target: &str,
        text: &str,
    ) -> Result<(String, ThreadKey, bool), DaemonError> {
        let summary = self.resolve_target_summary(target, pi_utils::time::unix_timestamp_ms())?;
        let maybe_cached = self
            .cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&summary.thread)
            .cloned();

        if let Some(cached) = maybe_cached {
            let current = cached.session.current();
            if !current.is_idle() {
                current
                    .steer(text.to_owned())
                    .await
                    .map_err(|err| DaemonError::TransientStorage(err.to_string()))?;
                return Ok((summary.session_id, summary.thread, true));
            }
        }
        Ok((summary.session_id, summary.thread, false))
    }

    async fn interrupt_session(&self, target: &str) -> Result<(String, bool), DaemonError> {
        let trimmed = target.trim();
        if !trimmed.is_empty() && trimmed != "latest" {
            let cached_entries: Vec<_> = self
                .cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .values()
                .cloned()
                .collect();
            if let Some((session_id, cached)) = cached_entries.into_iter().find_map(|cached| {
                let sid = cached.session.id();
                (sid == trimmed || cached.thread.to_string() == trimmed).then_some((sid, cached))
            }) {
                let current = cached.session.current();
                let was_running = !current.is_idle();
                current.abort();
                return Ok((session_id, was_running));
            }
        }

        let summary = self.resolve_target_summary(target, pi_utils::time::unix_timestamp_ms())?;
        let maybe_cached = self
            .cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&summary.thread)
            .cloned();

        if let Some(cached) = maybe_cached {
            let current = cached.session.current();
            let was_running = !current.is_idle();
            current.abort();
            return Ok((summary.session_id, was_running));
        }
        Ok((summary.session_id, false))
    }

    async fn release_session_lease(
        &self,
        target: &str,
    ) -> Result<SessionLeaseRelease, DaemonError> {
        let summary = self.resolve_target_summary(target, pi_utils::time::unix_timestamp_ms())?;
        let maybe_cached = self
            .cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&summary.thread)
            .cloned();

        if let Some(cached) = maybe_cached {
            cached.session.current().abort_and_wait().await;
            let _ = DaemonSessionRunner::release_session_lease(self, &summary.thread).await;
        }

        let final_jsonl_path = if summary.session_jsonl_path.exists() {
            summary.session_jsonl_path
        } else {
            PathBuf::from(&summary.session_jsonl_path)
        };

        Ok(SessionLeaseRelease {
            session_id: summary.session_id,
            thread: summary.thread,
            session_jsonl_path: final_jsonl_path,
            cwd: summary.cwd,
            worktree_path: summary.worktree_path,
            branch: summary.branch,
        })
    }

    async fn handoff_session(
        &self,
        thread: &ThreadKey,
        session_id_or_path: &str,
    ) -> Result<DaemonHandoffReport, DaemonError> {
        let target_path = self.resolve_adoptable_session_path(session_id_or_path)?;
        let canonical = fs::canonicalize(&target_path).unwrap_or(target_path);
        let session_id = self.adopt_session(thread, &canonical).await?;
        Ok(DaemonHandoffReport {
            session_id,
            thread: thread.clone(),
            session_jsonl_path: canonical,
        })
    }

    fn list_worktrees(&self) -> Result<Vec<DaemonWorktreeInfo>, DaemonError> {
        self.worktrees
            .list()
            .map(|list| list.into_iter().map(to_worktree_info).collect())
            .map_err(DaemonError::InvalidInput)
    }

    fn prune_worktrees(&self, max_idle_ms: i64) -> Result<Vec<DaemonWorktreeInfo>, DaemonError> {
        self.worktrees
            .prune_clean_idle(max_idle_ms)
            .map(|list| list.into_iter().map(to_worktree_info).collect())
            .map_err(DaemonError::InvalidInput)
    }

    async fn reload_host(&self) -> Result<Vec<String>, DaemonError> {
        self.dreaming_scheduler.reset_scan_throttle();
        Ok(Vec::new())
    }

    async fn run_dream(&self, force: bool, now_ms: i64) -> Result<DaemonDreamReport, DaemonError> {
        DaemonSessionRunner::run_dream(self, force, now_ms).await
    }

    fn dreaming_state(&self) -> Result<Option<DreamingState>, DaemonError> {
        DaemonSessionRunner::dreaming_state(self)
    }

    fn should_run_idle_dream(
        &self,
        now_ms: i64,
        active_runs: usize,
        last_ordinary_activity_ms: i64,
    ) -> Result<bool, DaemonError> {
        DaemonSessionRunner::should_run_idle_dream(
            self,
            now_ms,
            active_runs,
            last_ordinary_activity_ms,
        )
    }

    async fn poll_idle_dream(
        &self,
        now_ms: i64,
        active_runs: usize,
        last_ordinary_activity_ms: i64,
    ) -> Result<Option<DaemonDreamReport>, DaemonError> {
        DaemonSessionRunner::poll_idle_dream(self, now_ms, active_runs, last_ordinary_activity_ms)
            .await
    }

    async fn shutdown(&self) -> Result<(), DaemonError> {
        DaemonSessionRunner::shutdown(self).await
    }
}
