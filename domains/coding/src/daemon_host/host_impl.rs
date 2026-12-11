use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use async_trait::async_trait;
use pi::session::{AgentSessionEvent, SessionObservation, SessionUpdate};
use pi_core::{AgentEvent, ContentBlock, StreamEvent};
use pi_daemon::{
    DaemonError, DaemonHandoffReport, DaemonLiveEvent, DaemonSessionHost, DaemonSessionSnapshot,
    DaemonSessionSummary, DaemonWorktreeInfo, HostClaimOutcome, InboxClaim, LiveEventSink,
    SessionLeaseRelease,
};
use pi_plugin::channel::ThreadKey;
use tokio::sync::oneshot;

use super::workspace_tool::read_persisted_workspace_state;
use super::worktrees::ManagedWorktree;
use super::{CodingDaemonSessionRunner, PersistedThreadBinding};

pub(super) struct LiveObserverGuard {
    stop_tx: Option<oneshot::Sender<()>>,
    handle: tokio::task::JoinHandle<()>,
}

impl LiveObserverGuard {
    pub(super) async fn finish(mut self) {
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.send(());
        }
        let _ = self.handle.await;
    }
}

pub(super) fn spawn_live_event_forwarder(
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

impl CodingDaemonSessionRunner {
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
                if binding.session_id.trim().is_empty() {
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
                        is_guest_oncall: binding.is_guest_oncall,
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
                    is_guest_oncall: cached.is_guest_oncall,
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
impl DaemonSessionHost for CodingDaemonSessionRunner {
    fn set_live_event_sink(&self, sink: Option<LiveEventSink>) {
        *self
            .live_event_sink
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = sink;
    }

    async fn execute_claim(&self, claim: InboxClaim) -> Result<HostClaimOutcome, DaemonError> {
        let outcome = CodingDaemonSessionRunner::execute_claim(self, claim).await?;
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
        CodingDaemonSessionRunner::evict_idle_sessions(self).await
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
            std::sync::Arc::unwrap_or_clone(cached.session.current().snapshot().agent.messages)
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
            let _ = CodingDaemonSessionRunner::release_session_lease(self, &summary.thread).await;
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

    async fn shutdown(&self) -> Result<(), DaemonError> {
        CodingDaemonSessionRunner::shutdown(self).await
    }
}
