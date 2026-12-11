//! Domain-neutral global timer ticker and bounded `follow_up` chain-depth helpers.
//!
//! `pi-daemon-kernel` remains completely independent of Coding domain crates (`pi-plugin-schedule`,
//! `pi-workspace`). Domain hosts adapt their schedule stores to [`DueTimerSource`], while
//! [`GlobalTimerTicker`] admits due jobs into [`DurableInbox`] via [`DurableInbox::admit_trusted`],
//! retains per-job leases until execution settles, and tracks/resets bounded `follow_up`
//! `chain_depth` whenever a human `Prompt` or `ApprovalDecision` wakes a thread.

#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use pi_core::{AbortSignal, Environment};
use pi_plugin::channel::{ChannelPrincipal, InboundEnvelope, InboundKind, ThreadKey};

use crate::{DaemonError, DurableInbox, InboxClaim};

/// Canonical `Environment` metadata key carrying the current bounded `follow_up` alarm depth.
pub const FOLLOW_UP_DEPTH_METADATA_KEY: &str = "pi-rs.followup-depth";

/// Default logical `channel_id` used for timer wakes that are not bound to an external chat thread.
pub const TIMER_CHANNEL_ID: &str = "schedule";

/// Default principal `external_user_id` stamped on trusted timer wakes.
pub const TIMER_PRINCIPAL_ID: &str = "system:timer";

/// Terminal execution summary passed back to a [`TimerJobLease`] when an admitted timer claim settles.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimerRunOutcome {
    pub finished_at_ms: i64,
    pub session_id: Option<String>,
    pub output: String,
    pub error: Option<String>,
    pub aborted: bool,
    pub timed_out: bool,
}

impl TimerRunOutcome {
    pub fn completed(
        finished_at_ms: i64,
        session_id: Option<String>,
        output: impl Into<String>,
    ) -> Self {
        Self {
            finished_at_ms,
            session_id,
            output: output.into(),
            error: None,
            aborted: false,
            timed_out: false,
        }
    }

    pub fn failed(
        finished_at_ms: i64,
        session_id: Option<String>,
        error: impl Into<String>,
    ) -> Self {
        Self {
            finished_at_ms,
            session_id,
            output: String::new(),
            error: Some(error.into()),
            aborted: false,
            timed_out: false,
        }
    }
}

/// Opaque per-job execution lease held in memory while a claimed timer run is queued or running.
///
/// Keeping this lease alive inside [`GlobalTimerTicker`] allows domain schedule stores to hold
/// OS per-job `flock` handles across [`DurableInbox`] queuing and session execution, preventing
/// overlapping re-claims or false crash recovery while work is still pending.
pub trait TimerJobLease: Send + Sync {
    fn settle(self: Box<Self>, outcome: TimerRunOutcome) -> Result<(), DaemonError>;
}

type TimerSettleCallback = Box<dyn FnOnce(TimerRunOutcome) -> Result<(), DaemonError> + Send>;

struct ClosureTimerLease {
    callback: Mutex<Option<TimerSettleCallback>>,
}

impl TimerJobLease for ClosureTimerLease {
    fn settle(self: Box<Self>, outcome: TimerRunOutcome) -> Result<(), DaemonError> {
        let callback = self
            .callback
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        match callback {
            Some(cb) => cb(outcome),
            None => Ok(()),
        }
    }
}

/// Domain-neutral representation of a due timer attempt claimed from a [`DueTimerSource`].
pub struct DueTimerJob {
    pub run_id: String,
    pub job_id: String,
    pub job_name: String,
    pub prompt: String,
    pub workspace_hint: Option<String>,
    pub thread: Option<ThreadKey>,
    pub chain_depth: u32,
    pub scheduled_at_ms: Option<i64>,
    lease: Option<Box<dyn TimerJobLease>>,
}

impl fmt::Debug for DueTimerJob {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("DueTimerJob")
            .field("run_id", &self.run_id)
            .field("job_id", &self.job_id)
            .field("job_name", &self.job_name)
            .field("prompt", &self.prompt)
            .field("workspace_hint", &self.workspace_hint)
            .field("thread", &self.thread)
            .field("chain_depth", &self.chain_depth)
            .field("scheduled_at_ms", &self.scheduled_at_ms)
            .field("has_lease", &self.lease.is_some())
            .finish()
    }
}

impl DueTimerJob {
    pub fn new(
        run_id: impl Into<String>,
        job_id: impl Into<String>,
        job_name: impl Into<String>,
        prompt: impl Into<String>,
    ) -> Self {
        Self {
            run_id: run_id.into(),
            job_id: job_id.into(),
            job_name: job_name.into(),
            prompt: prompt.into(),
            workspace_hint: None,
            thread: None,
            chain_depth: 0,
            scheduled_at_ms: None,
            lease: None,
        }
    }

    pub fn with_workspace_hint(mut self, workspace_hint: Option<String>) -> Self {
        self.workspace_hint = workspace_hint;
        self
    }

    pub fn with_thread(mut self, thread: Option<ThreadKey>) -> Self {
        self.thread = thread;
        self
    }

    pub fn with_chain_depth(mut self, chain_depth: u32) -> Self {
        self.chain_depth = chain_depth;
        self
    }

    pub fn with_scheduled_at_ms(mut self, scheduled_at_ms: Option<i64>) -> Self {
        self.scheduled_at_ms = scheduled_at_ms;
        self
    }

    pub fn with_lease(mut self, lease: Box<dyn TimerJobLease>) -> Self {
        self.lease = Some(lease);
        self
    }

    pub fn with_on_settle(
        mut self,
        on_settle: impl FnOnce(TimerRunOutcome) -> Result<(), DaemonError> + Send + 'static,
    ) -> Self {
        self.lease = Some(Box::new(ClosureTimerLease {
            callback: Mutex::new(Some(Box::new(on_settle))),
        }));
        self
    }

    pub fn dedupe_key(&self) -> String {
        timer_dedupe_key(&self.job_id, &self.run_id)
    }
}

/// Deterministic idempotency key for a specific scheduled timer attempt.
pub fn timer_dedupe_key(job_id: &str, run_id: &str) -> String {
    format!("timer:{}:{}", job_id.trim(), run_id.trim())
}

/// Domain-injected source of due timer jobs across global and trusted workspace stores.
pub trait DueTimerSource: Send + Sync {
    fn claim_due(&self, now_ms: i64) -> Result<Vec<DueTimerJob>, DaemonError>;
}

/// Counts produced by a single [`GlobalTimerTicker::tick_once`] pass.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TimerTickReport {
    pub claimed_from_source: usize,
    pub enqueued: usize,
    pub deduplicated: usize,
}

/// Computes the effective bounded `follow_up` chain depth for an [`InboxClaim`].
///
/// Any human [`InboundKind::Prompt`] or [`InboundKind::ApprovalDecision`] resets the chain depth
/// back to `0`; pure [`InboundKind::TimerWake`] claims propagate their persisted `chain_depth`.
pub fn effective_chain_depth_for_claim(claim: &InboxClaim) -> u32 {
    if claim.envelopes.iter().any(|envelope| {
        matches!(
            envelope.kind,
            InboundKind::Prompt { .. } | InboundKind::ApprovalDecision { .. }
        )
    }) {
        return 0;
    }
    claim
        .envelopes
        .iter()
        .filter_map(|envelope| match envelope.kind {
            InboundKind::TimerWake { chain_depth, .. } => Some(chain_depth),
            _ => None,
        })
        .max()
        .unwrap_or(0)
}

/// Attaches `chain_depth` under [`FOLLOW_UP_DEPTH_METADATA_KEY`] in `env`.
pub fn apply_chain_depth_to_environment(
    env: &Environment,
    chain_depth: u32,
) -> Result<Environment, serde_json::Error> {
    env.with_metadata(FOLLOW_UP_DEPTH_METADATA_KEY, &chain_depth)
}

/// Global daemon timer loop claiming due jobs from [`DueTimerSource`] and admitting them
/// into [`DurableInbox`] as trusted [`InboundKind::TimerWake`] events.
#[derive(Clone)]
pub struct GlobalTimerTicker {
    source: Arc<dyn DueTimerSource>,
    inbox: DurableInbox,
    active_leases: Arc<Mutex<HashMap<String, Box<dyn TimerJobLease>>>>,
    thread_chain_depths: Arc<Mutex<HashMap<ThreadKey, u32>>>,
}

impl fmt::Debug for GlobalTimerTicker {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let active_leases = self
            .active_leases
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len();
        formatter
            .debug_struct("GlobalTimerTicker")
            .field("active_leases", &active_leases)
            .finish_non_exhaustive()
    }
}

impl GlobalTimerTicker {
    pub fn new(source: Arc<dyn DueTimerSource>, inbox: DurableInbox) -> Self {
        Self {
            source,
            inbox,
            active_leases: Arc::new(Mutex::new(HashMap::new())),
            thread_chain_depths: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn inbox(&self) -> &DurableInbox {
        &self.inbox
    }

    pub fn active_lease_count(&self) -> usize {
        self.active_leases
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }

    pub fn thread_chain_depth(&self, thread: &ThreadKey) -> u32 {
        self.thread_chain_depths
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(thread)
            .copied()
            .unwrap_or(0)
    }

    /// Updates per-thread tracked chain depth for `claim` (resetting to `0` on human
    /// `Prompt` or `ApprovalDecision`, updating on `TimerWake`, and preserving existing
    /// thread depth on non-human `Alert` / `Control` claims) and returns the effective
    /// chain depth for this run.
    pub fn observe_claim_chain_depth(&self, claim: &InboxClaim) -> u32 {
        let has_human_reset = claim.envelopes.iter().any(|envelope| {
            matches!(
                envelope.kind,
                InboundKind::Prompt { .. } | InboundKind::ApprovalDecision { .. }
            )
        });
        let max_timer_depth = claim
            .envelopes
            .iter()
            .filter_map(|envelope| match envelope.kind {
                InboundKind::TimerWake { chain_depth, .. } => Some(chain_depth),
                _ => None,
            })
            .max();

        let mut depths = self
            .thread_chain_depths
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        if has_human_reset {
            depths.remove(&claim.thread);
            0
        } else if let Some(depth) = max_timer_depth {
            if depth == 0 {
                depths.remove(&claim.thread);
            } else {
                depths.insert(claim.thread.clone(), depth);
            }
            depth
        } else {
            depths.get(&claim.thread).copied().unwrap_or(0)
        }
    }

    /// Claims all due jobs at `now_ms` and admits them into [`DurableInbox`].
    pub fn tick_once(&self, now_ms: i64) -> Result<TimerTickReport, DaemonError> {
        let due_jobs = self.source.claim_due(now_ms)?;
        let mut report = TimerTickReport {
            claimed_from_source: due_jobs.len(),
            enqueued: 0,
            deduplicated: 0,
        };
        let mut first_error: Option<DaemonError> = None;

        for mut job in due_jobs {
            let lease = job.lease.take();
            let job_id = job.job_id.trim().to_owned();
            let run_id = job.run_id.trim().to_owned();
            if job_id.is_empty() || run_id.is_empty() {
                let message = "due timer job requires non-empty `job_id` and `run_id`".to_owned();
                if first_error.is_none() {
                    first_error = Some(DaemonError::InvalidInput(message.clone()));
                }
                settle_rejected_lease(lease, now_ms, message, &mut first_error);
                continue;
            }
            let dedupe_key = timer_dedupe_key(&job_id, &run_id);
            let thread = job
                .thread
                .take()
                .unwrap_or_else(|| ThreadKey::new(TIMER_CHANNEL_ID, format!("job:{job_id}")));
            let sender = ChannelPrincipal::new(TIMER_PRINCIPAL_ID)
                .with_display_name("Scheduled Timer")
                .with_verified_owner(true);
            let kind = InboundKind::TimerWake {
                job_id,
                job_name: job.job_name.clone(),
                prompt: job.prompt.clone(),
                workspace_hint: job.workspace_hint.clone(),
                chain_depth: job.chain_depth,
            };
            let envelope = InboundEnvelope::new(thread, sender, kind)
                .with_dedupe_key(dedupe_key.clone())
                .with_external_message_id(run_id)
                .with_received_at_ms(now_ms);

            match self.inbox.admit_trusted(envelope, now_ms) {
                Ok(
                    crate::AdmitOutcome::Queued { .. }
                    | crate::AdmitOutcome::Coalesced { .. }
                    | crate::AdmitOutcome::Paired { .. },
                ) => {
                    report.enqueued += 1;
                    if let Some(lease) = lease {
                        self.active_leases
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .insert(dedupe_key, lease);
                    }
                }
                Ok(crate::AdmitOutcome::Deduplicated { .. }) => {
                    report.deduplicated += 1;
                    drop(lease);
                }
                Ok(crate::AdmitOutcome::Dropped { reason }) => {
                    settle_rejected_lease(lease, now_ms, reason, &mut first_error);
                }
                Err(err) => {
                    let reason = err.to_string();
                    if first_error.is_none() {
                        first_error = Some(err);
                    }
                    settle_rejected_lease(lease, now_ms, reason, &mut first_error);
                }
            }
        }

        if let Some(err) = first_error {
            return Err(err);
        }
        Ok(report)
    }

    /// Settles and releases any held [`TimerJobLease`]s associated with `claim`.
    pub fn settle_claim(
        &self,
        claim: &InboxClaim,
        outcome: TimerRunOutcome,
    ) -> Result<usize, DaemonError> {
        let mut leases_to_settle = Vec::new();
        {
            let mut guard = self
                .active_leases
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for envelope in &claim.envelopes {
                if let Some(key) = envelope.dedupe_key.as_deref()
                    && let Some(lease) = guard.remove(key)
                {
                    leases_to_settle.push(lease);
                    continue;
                }
                if let (InboundKind::TimerWake { job_id, .. }, Some(run_id)) =
                    (&envelope.kind, envelope.external_message_id.as_deref())
                {
                    let fallback_key = timer_dedupe_key(job_id, run_id);
                    if let Some(lease) = guard.remove(&fallback_key) {
                        leases_to_settle.push(lease);
                    }
                }
            }
        }

        let mut settled = 0;
        for lease in leases_to_settle {
            lease.settle(outcome.clone())?;
            settled += 1;
        }
        Ok(settled)
    }

    /// Runs the periodic global timer ticker until `cancel` is signalled.
    pub async fn run(
        &self,
        poll_interval: Duration,
        cancel: AbortSignal,
    ) -> Result<(), DaemonError> {
        let interval = if poll_interval.is_zero() {
            Duration::from_secs(1)
        } else {
            poll_interval
        };
        while !cancel.is_aborted() {
            let ticker = self.clone();
            let now_ms = pi_utils::time::unix_timestamp_ms();
            tokio::task::spawn_blocking(move || ticker.tick_once(now_ms))
                .await
                .map_err(|error| {
                    DaemonError::TransientStorage(format!("timer ticker task panicked: {error}"))
                })??;
            tokio::select! {
                biased;
                () = cancel.wait() => break,
                () = tokio::time::sleep(interval) => {}
            }
        }
        Ok(())
    }
}

fn settle_rejected_lease(
    lease: Option<Box<dyn TimerJobLease>>,
    now_ms: i64,
    reason: String,
    first_error: &mut Option<DaemonError>,
) {
    if let Some(lease) = lease
        && let Err(settle_err) = lease.settle(TimerRunOutcome::failed(now_ms, None, reason))
        && first_error.is_none()
    {
        *first_error = Some(settle_err);
    }
}
