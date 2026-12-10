//! Domain-neutral global timer ticker and bounded `follow_up` chain-depth helpers.
//!
//! `pi-daemon` remains completely independent of Coding domain crates (`pi-plugin-schedule`,
//! `pi-workspace`). Domain hosts adapt their schedule stores to [`DueTimerSource`], while
//! [`GlobalTimerTicker`] admits due jobs into [`DurableInbox`] via [`DurableInbox::admit_trusted`],
//! retains per-job leases until execution settles, and tracks/resets bounded `follow_up`
//! `chain_depth` whenever a human `Prompt` or `ApprovalDecision` wakes a thread.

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

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use pi_plugin::channel::{ApprovalAction, ControlAction, ReplyPolicy};

    use super::*;
    use crate::{DaemonStore, PairingService, PrivateDaemonDir};

    #[derive(Debug, Clone)]
    struct MockJob {
        job_id: String,
        name: String,
        prompt: String,
        workspace_hint: Option<String>,
        chain_depth: u32,
        next_run_at_ms: Option<i64>,
        interval_ms: Option<i64>,
        enabled: bool,
        runs: u64,
    }

    #[derive(Default)]
    struct MockTimerState {
        jobs: Vec<MockJob>,
        held_locks: HashSet<String>,
        settled_runs: Vec<(String, String, TimerRunOutcome)>,
        replay_duplicate: Option<(String, String)>,
    }

    #[derive(Clone, Default)]
    struct MockTimerSource {
        state: Arc<Mutex<MockTimerState>>,
    }

    impl MockTimerSource {
        fn add_job(&self, job: MockJob) {
            self.state.lock().unwrap().jobs.push(job);
        }

        fn inject_duplicate_replay(&self, job_id: &str, run_id: &str) {
            self.state.lock().unwrap().replay_duplicate =
                Some((job_id.to_owned(), run_id.to_owned()));
        }

        fn is_locked(&self, job_id: &str) -> bool {
            self.state.lock().unwrap().held_locks.contains(job_id)
        }

        fn settled_count(&self) -> usize {
            self.state.lock().unwrap().settled_runs.len()
        }
    }

    impl DueTimerSource for MockTimerSource {
        fn claim_due(&self, now_ms: i64) -> Result<Vec<DueTimerJob>, DaemonError> {
            let mut guard = self.state.lock().unwrap();
            let mut due_jobs = Vec::new();

            if let Some((dup_job_id, dup_run_id)) = guard.replay_duplicate.take() {
                due_jobs.push(DueTimerJob::new(
                    dup_run_id,
                    dup_job_id,
                    "duplicate-replay",
                    "should deduplicate",
                ));
            }

            let job_count = guard.jobs.len();
            for idx in 0..job_count {
                let is_due = guard.jobs[idx].enabled
                    && guard.jobs[idx]
                        .next_run_at_ms
                        .is_some_and(|at| at <= now_ms);
                if !is_due {
                    continue;
                }
                let job_id = guard.jobs[idx].job_id.clone();
                if guard.held_locks.contains(&job_id) {
                    continue;
                }
                guard.held_locks.insert(job_id.clone());

                let job = &mut guard.jobs[idx];
                let scheduled_at = job.next_run_at_ms;
                job.runs += 1;
                let run_id = format!("run-{}-{}", job.job_id, job.runs);
                if let Some(interval) = job.interval_ms {
                    job.next_run_at_ms = Some(now_ms + interval);
                } else {
                    job.enabled = false;
                    job.next_run_at_ms = None;
                }

                let state = Arc::clone(&self.state);
                let settle_job_id = job.job_id.clone();
                let settle_run_id = run_id.clone();
                due_jobs.push(
                    DueTimerJob::new(
                        run_id,
                        job.job_id.clone(),
                        job.name.clone(),
                        job.prompt.clone(),
                    )
                    .with_workspace_hint(job.workspace_hint.clone())
                    .with_chain_depth(job.chain_depth)
                    .with_scheduled_at_ms(scheduled_at)
                    .with_on_settle(move |outcome| {
                        let mut st = state.lock().unwrap();
                        st.held_locks.remove(&settle_job_id);
                        st.settled_runs
                            .push((settle_job_id, settle_run_id, outcome));
                        Ok(())
                    }),
                );
            }

            Ok(due_jobs)
        }
    }

    #[test]
    fn global_timer_ticker_enqueues_due_jobs_into_durable_inbox_without_double_claiming() {
        let sandbox = tempfile::tempdir().expect("create tempdir");
        let dir = PrivateDaemonDir::open(&sandbox.path().join("agent")).expect("open daemon dir");
        let store = DaemonStore::open(&dir).expect("open store");
        let pairing = PairingService::new(store.clone());
        let inbox = DurableInbox::new(store, pairing);

        let source = MockTimerSource::default();
        source.add_job(MockJob {
            job_id: "job-followup-1".to_owned(),
            name: "recheck-deploy".to_owned(),
            prompt: "Verify rollout pods are Ready".to_owned(),
            workspace_hint: Some("/srv/checkout".to_owned()),
            chain_depth: 3,
            next_run_at_ms: Some(1_000),
            interval_ms: None,
            enabled: true,
            runs: 0,
        });
        source.add_job(MockJob {
            job_id: "job-cron-1".to_owned(),
            name: "nightly-audit".to_owned(),
            prompt: "Audit error rates".to_owned(),
            workspace_hint: None,
            chain_depth: 0,
            next_run_at_ms: Some(1_000),
            interval_ms: Some(1_000),
            enabled: true,
            runs: 0,
        });

        let ticker = GlobalTimerTicker::new(Arc::new(source.clone()), inbox.clone());

        // 1. First tick at t=1_000 claims both due jobs and admits them into DurableInbox.
        let report1 = ticker.tick_once(1_000).expect("first tick");
        assert_eq!(report1.claimed_from_source, 2);
        assert_eq!(report1.enqueued, 2);
        assert_eq!(report1.deduplicated, 0);
        assert_eq!(ticker.active_lease_count(), 2);
        assert!(source.is_locked("job-followup-1"));
        assert!(source.is_locked("job-cron-1"));

        // 2. Second tick at t=2_500 BEFORE runner settles active claims:
        //    - recurring `job-cron-1` is already past `next_run_at_ms = 2_000`, yet its per-job
        //      lease is still held so it is NOT double-claimed;
        //    - duplicate `(job-followup-1, run-job-followup-1-1)` is deduplicated by DurableInbox.
        source.inject_duplicate_replay("job-followup-1", "run-job-followup-1-1");
        let report2 = ticker.tick_once(2_500).expect("second tick");
        assert_eq!(report2.enqueued, 0);
        assert_eq!(report2.deduplicated, 1);
        assert_eq!(ticker.active_lease_count(), 2);

        // 3. Claim both queued TimerWake events from DurableInbox and verify payload + chain_depth.
        let claim1 = inbox
            .claim_next_ready(2_500, 4)
            .expect("claim 1")
            .expect("first timer claim present");
        let claim2 = inbox
            .claim_next_ready(2_500, 4)
            .expect("claim 2")
            .expect("second timer claim present");
        assert_eq!(
            inbox.claim_next_ready(2_500, 4).expect("no third claim"),
            None
        );

        assert_eq!(
            claim1.thread,
            ThreadKey::new("schedule", "job:job-followup-1")
        );
        assert_eq!(effective_chain_depth_for_claim(&claim1), 3);
        assert_eq!(ticker.observe_claim_chain_depth(&claim1), 3);
        assert!(matches!(
            &claim1.envelopes[0].kind,
            InboundKind::TimerWake {
                job_id,
                job_name,
                prompt,
                workspace_hint,
                chain_depth: 3,
            } if job_id == "job-followup-1"
                && job_name == "recheck-deploy"
                && prompt == "Verify rollout pods are Ready"
                && workspace_hint.as_deref() == Some("/srv/checkout")
        ));

        assert_eq!(claim2.thread, ThreadKey::new("schedule", "job:job-cron-1"));
        assert_eq!(effective_chain_depth_for_claim(&claim2), 0);

        // 4. Settle both claims: OS/per-job locks release cleanly.
        inbox
            .complete_claim(&claim1.claim_id, 2_600)
            .expect("complete claim1");
        assert_eq!(
            ticker
                .settle_claim(
                    &claim1,
                    TimerRunOutcome::completed(2_600, Some("sess-1".to_owned()), "ok")
                )
                .expect("settle claim1"),
            1
        );
        inbox
            .complete_claim(&claim2.claim_id, 2_700)
            .expect("complete claim2");
        assert_eq!(
            ticker
                .settle_claim(
                    &claim2,
                    TimerRunOutcome::completed(2_700, Some("sess-2".to_owned()), "ok")
                )
                .expect("settle claim2"),
            1
        );
        assert_eq!(ticker.active_lease_count(), 0);
        assert!(!source.is_locked("job-followup-1"));
        assert!(!source.is_locked("job-cron-1"));
        assert_eq!(source.settled_count(), 2);

        // 5. Third tick at t=3_000: one-shot follow-up stays consumed; recurring cron claims next run.
        let report3 = ticker.tick_once(3_000).expect("third tick");
        assert_eq!(report3.enqueued, 1);
        let claim3 = inbox
            .claim_next_ready(3_000, 4)
            .expect("claim 3")
            .expect("next recurring claim");
        assert_eq!(claim3.thread, ThreadKey::new("schedule", "job:job-cron-1"));
    }

    #[test]
    fn human_prompt_and_approval_decision_reset_effective_chain_depth_to_zero() {
        let sandbox = tempfile::tempdir().expect("create tempdir");
        let dir = PrivateDaemonDir::open(&sandbox.path().join("agent")).expect("open daemon dir");
        let store = DaemonStore::open(&dir).expect("open store");
        let pairing = PairingService::new(store.clone());
        let inbox = DurableInbox::new(store, pairing);
        let source = MockTimerSource::default();
        let ticker = GlobalTimerTicker::new(Arc::new(source), inbox.clone());

        let shared_thread = ThreadKey::new("feishu", "dm-owner");

        // 1. Timer wake at chain_depth=5 sets thread depth to 5.
        inbox
            .admit_trusted(
                InboundEnvelope::new(
                    shared_thread.clone(),
                    ChannelPrincipal::new(TIMER_PRINCIPAL_ID),
                    InboundKind::TimerWake {
                        job_id: "j-5".to_owned(),
                        job_name: "check".to_owned(),
                        prompt: "check status".to_owned(),
                        workspace_hint: None,
                        chain_depth: 5,
                    },
                )
                .with_dedupe_key("timer:j-5:r-1"),
                1_000,
            )
            .expect("admit timer wake");
        let timer_claim = inbox
            .claim_next_ready(1_000, 4)
            .expect("claim timer")
            .expect("timer claim");
        assert_eq!(ticker.observe_claim_chain_depth(&timer_claim), 5);
        assert_eq!(ticker.thread_chain_depth(&shared_thread), 5);
        let env = apply_chain_depth_to_environment(&Environment::empty(), 5).expect("apply env");
        assert_eq!(
            env.metadata::<u32>(FOLLOW_UP_DEPTH_METADATA_KEY)
                .expect("decode metadata"),
            Some(5)
        );
        inbox
            .complete_claim(&timer_claim.claim_id, 1_100)
            .expect("complete timer claim");

        // 2. Human Prompt on the same thread resets chain_depth to 0.
        inbox
            .admit_trusted(
                InboundEnvelope::new(
                    shared_thread.clone(),
                    ChannelPrincipal::new("owner-alice"),
                    InboundKind::Prompt {
                        text: "What did you find?".to_owned(),
                        attachments: Vec::new(),
                        workspace_hint: None,
                        reply_policy: ReplyPolicy::Conversational,
                    },
                ),
                1_200,
            )
            .expect("admit human prompt");
        let prompt_claim = inbox
            .claim_next_ready(1_200, 4)
            .expect("claim prompt")
            .expect("prompt claim");
        assert_eq!(effective_chain_depth_for_claim(&prompt_claim), 0);
        assert_eq!(ticker.observe_claim_chain_depth(&prompt_claim), 0);
        assert_eq!(ticker.thread_chain_depth(&shared_thread), 0);
        inbox
            .complete_claim(&prompt_claim.claim_id, 1_300)
            .expect("complete prompt claim");

        // 3. Another timer wake raises depth to 4, then human ApprovalDecision resets it to 0.
        inbox
            .admit_trusted(
                InboundEnvelope::new(
                    shared_thread.clone(),
                    ChannelPrincipal::new(TIMER_PRINCIPAL_ID),
                    InboundKind::TimerWake {
                        job_id: "j-4".to_owned(),
                        job_name: "check-again".to_owned(),
                        prompt: "recheck".to_owned(),
                        workspace_hint: None,
                        chain_depth: 4,
                    },
                )
                .with_dedupe_key("timer:j-4:r-1"),
                1_400,
            )
            .expect("admit timer wake 2");
        let timer_claim2 = inbox
            .claim_next_ready(1_400, 4)
            .expect("claim timer 2")
            .expect("timer claim 2");
        assert_eq!(ticker.observe_claim_chain_depth(&timer_claim2), 4);
        assert_eq!(ticker.thread_chain_depth(&shared_thread), 4);
        inbox
            .complete_claim(&timer_claim2.claim_id, 1_500)
            .expect("complete timer claim 2");

        inbox
            .admit_trusted(
                InboundEnvelope::new(
                    shared_thread.clone(),
                    ChannelPrincipal::new("owner-alice"),
                    InboundKind::ApprovalDecision {
                        approval_id: "appr-1".to_owned(),
                        decision: ApprovalAction::Approve,
                        actor_id: "owner-alice".to_owned(),
                    },
                ),
                1_600,
            )
            .expect("admit approval decision");
        let approval_claim = inbox
            .claim_next_ready(1_600, 4)
            .expect("claim approval")
            .expect("approval claim");
        assert_eq!(effective_chain_depth_for_claim(&approval_claim), 0);
        assert_eq!(ticker.observe_claim_chain_depth(&approval_claim), 0);
        assert_eq!(ticker.thread_chain_depth(&shared_thread), 0);
    }

    #[tokio::test]
    async fn global_timer_ticker_run_loop_ticks_and_exits_on_abort_signal() {
        let sandbox = tempfile::tempdir().expect("create tempdir");
        let dir = PrivateDaemonDir::open(&sandbox.path().join("agent")).expect("open daemon dir");
        let store = DaemonStore::open(&dir).expect("open store");
        let pairing = PairingService::new(store.clone());
        let inbox = DurableInbox::new(store, pairing);
        let source = MockTimerSource::default();
        source.add_job(MockJob {
            job_id: "job-loop-1".to_owned(),
            name: "poll".to_owned(),
            prompt: "check health".to_owned(),
            workspace_hint: None,
            chain_depth: 1,
            next_run_at_ms: Some(0),
            interval_ms: None,
            enabled: true,
            runs: 0,
        });

        let ticker = GlobalTimerTicker::new(Arc::new(source), inbox.clone());
        let (abort, signal) = pi_core::AbortHandle::new();
        let loop_ticker = ticker.clone();
        let handle = tokio::spawn(async move {
            loop_ticker
                .run(Duration::from_millis(20), signal)
                .await
                .expect("run loop exits cleanly");
        });

        tokio::time::timeout(Duration::from_secs(5), async {
            while ticker.active_lease_count() == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("ticker loop should claim due job");

        abort.abort();
        handle.await.expect("join ticker task");
        let claimed = inbox
            .claim_next_ready(pi_utils::time::unix_timestamp_ms(), 4)
            .expect("claim from inbox")
            .expect("timer wake present");
        assert_eq!(effective_chain_depth_for_claim(&claimed), 1);
    }

    #[test]
    fn tick_once_settles_failed_jobs_continues_valid_siblings_and_never_leaks_post_settle_dedupe_leases()
     {
        struct BatchSource {
            batches: Mutex<Vec<Vec<DueTimerJob>>>,
        }

        impl DueTimerSource for BatchSource {
            fn claim_due(&self, _now_ms: i64) -> Result<Vec<DueTimerJob>, DaemonError> {
                let mut guard = self.batches.lock().unwrap();
                if guard.is_empty() {
                    Ok(Vec::new())
                } else {
                    Ok(guard.remove(0))
                }
            }
        }

        let sandbox = tempfile::tempdir().expect("create tempdir");
        let dir = PrivateDaemonDir::open(&sandbox.path().join("agent")).expect("open daemon dir");
        let store = DaemonStore::open(&dir).expect("open store");
        let pairing = PairingService::new(store.clone());
        let inbox = DurableInbox::new(store, pairing);

        let settled_outcomes: Arc<Mutex<Vec<(String, TimerRunOutcome)>>> =
            Arc::new(Mutex::new(Vec::new()));
        let record_settle = |tag: &str| {
            let log = Arc::clone(&settled_outcomes);
            let tag = tag.to_owned();
            move |outcome: TimerRunOutcome| {
                log.lock().unwrap().push((tag, outcome));
                Ok(())
            }
        };

        // Batch 1 contains:
        //   [0] valid one-shot job-a,
        //   [1] invalid job with empty run_id (fails ID validation),
        //   [2] job with blank thread.channel_id (fails inbox.admit_trusted),
        //   [3] valid one-shot job-b AFTER the failures (must still be admitted!).
        let batch1 = vec![
            DueTimerJob::new("run-a-1", "job-a", "valid-a", "check a")
                .with_chain_depth(1)
                .with_on_settle(record_settle("job-a")),
            DueTimerJob::new("   ", "job-bad-id", "bad-id", "never runs")
                .with_on_settle(record_settle("job-bad-id")),
            DueTimerJob::new(
                "run-bad-thread",
                "job-bad-thread",
                "bad-thread",
                "never runs",
            )
            .with_thread(Some(ThreadKey::new("   ", "conv-1")))
            .with_on_settle(record_settle("job-bad-thread")),
            DueTimerJob::new("run-b-1", "job-b", "valid-b", "check b")
                .with_chain_depth(2)
                .with_on_settle(record_settle("job-b")),
        ];

        // Batch 2 replays already-settled `(job-a, run-a-1)` with a fresh lease attached
        // inside the 24h dedupe TTL window: must NOT re-insert/leak the lease into `active_leases`.
        let leaked_guard = Arc::new(());
        let guard_for_dup = Arc::clone(&leaked_guard);
        let batch2 = vec![
            DueTimerJob::new("run-a-1", "job-a", "dup-after-settle", "check a").with_on_settle(
                move |_outcome| {
                    let _keep = &guard_for_dup;
                    Ok(())
                },
            ),
        ];

        let source = Arc::new(BatchSource {
            batches: Mutex::new(vec![batch1, batch2]),
        });
        let ticker = GlobalTimerTicker::new(source, inbox.clone());

        // 1. Batch 1 returns the captured validation error, settles both failed leases immediately,
        //    and STILL admits both valid siblings (`job-a` and `job-b`) into `DurableInbox`.
        let err = ticker
            .tick_once(1_000)
            .expect_err("batch with invalid job must surface error");
        assert!(matches!(err, DaemonError::InvalidInput(_)));
        assert_eq!(ticker.active_lease_count(), 2);

        {
            let log = settled_outcomes.lock().unwrap();
            assert_eq!(
                log.len(),
                2,
                "both failed jobs must have their leases settled"
            );
            assert_eq!(log[0].0, "job-bad-id");
            assert!(log[0].1.error.is_some());
            assert_eq!(log[1].0, "job-bad-thread");
            assert!(log[1].1.error.is_some());
        }

        // Claim and settle both valid siblings (`job-a` and `job-b`).
        let claim_a = inbox
            .claim_next_ready(1_000, 4)
            .expect("claim a")
            .expect("job-a must be queued despite sibling failure");
        let claim_b = inbox
            .claim_next_ready(1_000, 4)
            .expect("claim b")
            .expect("job-b after failed jobs must still be queued");
        assert_eq!(claim_a.thread, ThreadKey::new("schedule", "job:job-a"));
        assert_eq!(claim_b.thread, ThreadKey::new("schedule", "job:job-b"));

        inbox
            .complete_claim(&claim_a.claim_id, 1_100)
            .expect("complete a");
        ticker
            .settle_claim(
                &claim_a,
                TimerRunOutcome::completed(1_100, Some("s-a".to_owned()), "done a"),
            )
            .expect("settle a");
        inbox
            .complete_claim(&claim_b.claim_id, 1_200)
            .expect("complete b");
        ticker
            .settle_claim(
                &claim_b,
                TimerRunOutcome::completed(1_200, Some("s-b".to_owned()), "done b"),
            )
            .expect("settle b");
        assert_eq!(ticker.active_lease_count(), 0);
        assert_eq!(settled_outcomes.lock().unwrap().len(), 4);

        // 2. Post-settlement duplicate replay carrying a lease must NOT leak into `active_leases`.
        let report2 = ticker
            .tick_once(1_500)
            .expect("post-settlement duplicate tick");
        assert_eq!(report2.deduplicated, 1);
        assert_eq!(report2.enqueued, 0);
        assert_eq!(
            ticker.active_lease_count(),
            0,
            "deduplicated post-settlement replay must not leak lease in active_leases"
        );
        assert_eq!(
            Arc::strong_count(&leaked_guard),
            1,
            "duplicate lease closure and its resources must be dropped immediately"
        );
    }

    #[test]
    fn non_human_alert_and_control_claims_preserve_thread_chain_depth_until_human_reset() {
        let sandbox = tempfile::tempdir().expect("create tempdir");
        let dir = PrivateDaemonDir::open(&sandbox.path().join("agent")).expect("open daemon dir");
        let store = DaemonStore::open(&dir).expect("open store");
        let pairing = PairingService::new(store.clone());
        let inbox = DurableInbox::new(store, pairing);
        let ticker = GlobalTimerTicker::new(Arc::new(MockTimerSource::default()), inbox.clone());

        let thread = ThreadKey::new("feishu", "dm-owner");

        // 1. TimerWake establishes chain_depth = 5 on `thread`.
        inbox
            .admit_trusted(
                InboundEnvelope::new(
                    thread.clone(),
                    ChannelPrincipal::new(TIMER_PRINCIPAL_ID),
                    InboundKind::TimerWake {
                        job_id: "j-depth-5".to_owned(),
                        job_name: "watch".to_owned(),
                        prompt: "check pod".to_owned(),
                        workspace_hint: None,
                        chain_depth: 5,
                    },
                )
                .with_dedupe_key("timer:j-depth-5:r-1"),
                1_000,
            )
            .expect("admit timer");
        let timer_claim = inbox
            .claim_next_ready(1_000, 4)
            .expect("claim timer")
            .expect("timer claim");
        assert_eq!(ticker.observe_claim_chain_depth(&timer_claim), 5);
        assert_eq!(ticker.thread_chain_depth(&thread), 5);
        inbox
            .complete_claim(&timer_claim.claim_id, 1_100)
            .expect("complete timer");

        // 2. Automated Alert on `thread` must preserve tracked depth 5 (not reset to 0).
        inbox
            .admit_trusted(
                InboundEnvelope::new(
                    thread.clone(),
                    ChannelPrincipal::new("webhook:alertmanager"),
                    InboundKind::Alert {
                        title: "High error rate".to_owned(),
                        body: "5xx > 2%".to_owned(),
                        coalesce_key: None,
                        workspace_hint: None,
                    },
                ),
                1_200,
            )
            .expect("admit alert");
        let alert_claim = inbox
            .claim_next_ready(1_200, 4)
            .expect("claim alert")
            .expect("alert claim");
        assert_eq!(ticker.observe_claim_chain_depth(&alert_claim), 5);
        assert_eq!(ticker.thread_chain_depth(&thread), 5);
        inbox
            .complete_claim(&alert_claim.claim_id, 1_300)
            .expect("complete alert");

        // 3. Control directive on `thread` must also preserve tracked depth 5.
        inbox
            .admit_trusted(
                InboundEnvelope::new(
                    thread.clone(),
                    ChannelPrincipal::new("system:control"),
                    InboundKind::Control {
                        action: ControlAction::Interrupt,
                    },
                ),
                1_400,
            )
            .expect("admit control");
        let control_claim = inbox
            .claim_next_ready(1_400, 4)
            .expect("claim control")
            .expect("control claim");
        assert_eq!(ticker.observe_claim_chain_depth(&control_claim), 5);
        assert_eq!(ticker.thread_chain_depth(&thread), 5);
        inbox
            .complete_claim(&control_claim.claim_id, 1_500)
            .expect("complete control");

        // 4. Human Prompt resets `thread` chain_depth back to 0.
        inbox
            .admit_trusted(
                InboundEnvelope::new(
                    thread.clone(),
                    ChannelPrincipal::new("owner-alice"),
                    InboundKind::Prompt {
                        text: "I took a look, pause retries.".to_owned(),
                        attachments: Vec::new(),
                        workspace_hint: None,
                        reply_policy: ReplyPolicy::Conversational,
                    },
                ),
                1_600,
            )
            .expect("admit human prompt");
        let prompt_claim = inbox
            .claim_next_ready(1_600, 4)
            .expect("claim prompt")
            .expect("prompt claim");
        assert_eq!(ticker.observe_claim_chain_depth(&prompt_claim), 0);
        assert_eq!(ticker.thread_chain_depth(&thread), 0);
    }
}
