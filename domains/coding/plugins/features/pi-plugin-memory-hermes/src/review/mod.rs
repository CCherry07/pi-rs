//! Background self-improvement review scheduling, RAII invocation state,
//! detached ephemeral transport, and lifecycle flushes.

pub(crate) mod execution;
pub(crate) mod flush;
pub(crate) mod review_plugin;
pub(crate) mod transport;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use pi_core::{AbortHandle, AbortSignal};

#[derive(Default)]
pub(crate) struct SessionActivity {
    pub(crate) user_turn_count: u64,
    pub(crate) turns_since_review: u64,
    pub(crate) iterations_since_skill: u64,
    pub(crate) memory_due: bool,
    pub(crate) final_response: bool,
    pub(crate) running: Option<Arc<ReviewRun>>,
}

pub(crate) struct ReviewRun {
    pub(crate) abort: AbortHandle,
    pub(crate) finished: AbortSignal,
}

pub(crate) struct ReviewCompletion(AbortHandle);

impl Drop for ReviewCompletion {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Session-local review scheduling and single-flight cancellation coordinator.
#[derive(Default)]
pub(crate) struct ReviewScheduler {
    activity: Mutex<HashMap<String, SessionActivity>>,
}

impl ReviewScheduler {
    pub(crate) fn hydrate_session(
        &self,
        session_id: String,
        user_turn_count: u64,
        nudge_interval: u64,
    ) {
        let turns_since_review = if nudge_interval > 0 {
            user_turn_count % nudge_interval
        } else {
            0
        };
        self.activity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(
                session_id,
                SessionActivity {
                    user_turn_count,
                    turns_since_review,
                    ..SessionActivity::default()
                },
            );
    }

    pub(crate) fn record_user_turn(
        &self,
        session_id: String,
        nudge_interval: u64,
        memory_tool_active: bool,
    ) {
        let mut activities = self
            .activity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let state = activities.entry(session_id).or_default();
        state.user_turn_count = state.user_turn_count.saturating_add(1);
        state.final_response = false;
        if nudge_interval > 0 && memory_tool_active {
            state.turns_since_review += 1;
            if state.turns_since_review >= nudge_interval {
                state.turns_since_review = 0;
                state.memory_due = true;
            }
        }
    }

    pub(crate) fn record_assistant_turn(
        &self,
        session_id: String,
        skill_nudge_interval: u64,
        used_skill_manage: bool,
        final_response: bool,
    ) {
        let mut activities = self
            .activity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let state = activities.entry(session_id).or_default();
        if skill_nudge_interval > 0 {
            state.iterations_since_skill += 1;
            if used_skill_manage {
                state.iterations_since_skill = 0;
            }
        }
        state.final_response = final_response;
    }

    pub(crate) fn take_due_review(
        &self,
        session_id: &str,
        review_enabled: bool,
        skill_nudge_interval: u64,
        skill_manage_active: bool,
    ) -> Option<(bool, bool)> {
        let mut activities = self
            .activity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let state = activities.entry(session_id.to_string()).or_default();
        let memory = std::mem::take(&mut state.memory_due);
        let skills = skill_nudge_interval > 0
            && state.iterations_since_skill >= skill_nudge_interval
            && skill_manage_active;
        if skills {
            state.iterations_since_skill = 0;
        }
        if !review_enabled || !state.final_response || !(memory || skills) {
            return None;
        }
        state.final_response = false;
        Some((memory, skills))
    }

    pub(crate) fn begin_review(
        &self,
        session_id: String,
    ) -> Option<(AbortSignal, ReviewCompletion)> {
        let mut activities = self
            .activity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let state = activities.entry(session_id).or_default();
        if state
            .running
            .as_ref()
            .is_some_and(|run| !run.finished.is_aborted())
        {
            return None;
        }
        let (abort, signal) = AbortHandle::new();
        let (finish, finished) = AbortHandle::new();
        state.running = Some(Arc::new(ReviewRun { abort, finished }));
        Some((signal, ReviewCompletion(finish)))
    }

    pub(crate) async fn cancel_review(&self, session_id: &str) {
        let run = self
            .activity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(session_id)
            .and_then(|state| state.running.clone());
        if let Some(run) = run {
            run.abort.abort();
            let _ = tokio::time::timeout(Duration::from_secs(2), run.finished.wait()).await;
        }
    }

    pub(crate) fn user_turns(&self, session_id: &str) -> u64 {
        self.activity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(session_id)
            .map_or(0, |state| state.user_turn_count)
    }

    pub(crate) fn remove_session(&self, session_id: &str) {
        self.activity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(session_id);
    }

    #[cfg(test)]
    pub(crate) fn running_handles(&self) -> Vec<AbortSignal> {
        self.activity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .filter_map(|state| state.running.as_ref().map(|run| run.finished.clone()))
            .collect()
    }
}
