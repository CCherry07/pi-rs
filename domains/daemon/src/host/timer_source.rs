use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use pi_coding::{ProjectTrustEvaluation, ProjectTrustService};
use pi_daemon_kernel::{DaemonError, DueTimerJob, DueTimerSource, TimerRunOutcome};
use pi_plugin_workspace::{
    NamedWorkspacePreset, WORKSPACES_FILE_NAME, WorkspacesDocument, resolve_preset_cwd,
};

/// Coding-domain [`DueTimerSource`] scanning `<agent_dir>/schedule` and trusted project
/// `.pi/schedule` stores via [`pi_plugin_schedule::claim_due_jobs`], keeping per-job OS `flock`
/// handles alive inside [`DueTimerJob`] leases until [`pi_daemon_kernel::GlobalTimerTicker::settle_claim`] runs.
#[derive(Clone)]
pub struct CodingTimerSource {
    agent_dir: PathBuf,
    configured_cwd: Option<PathBuf>,
    project_trust: ProjectTrustService,
    extra_project_store_roots: Vec<PathBuf>,
    extra_presets: BTreeMap<String, NamedWorkspacePreset>,
}

impl std::fmt::Debug for CodingTimerSource {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CodingTimerSource")
            .field("agent_dir", &self.agent_dir)
            .field("configured_cwd", &self.configured_cwd)
            .field(
                "extra_project_store_roots",
                &self.extra_project_store_roots.len(),
            )
            .finish_non_exhaustive()
    }
}

impl CodingTimerSource {
    pub fn new(agent_dir: impl Into<PathBuf>, project_trust: ProjectTrustService) -> Self {
        Self {
            agent_dir: agent_dir.into(),
            configured_cwd: None,
            project_trust,
            extra_project_store_roots: Vec::new(),
            extra_presets: BTreeMap::new(),
        }
    }

    pub fn with_configured_cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.configured_cwd = Some(cwd.into());
        self
    }

    pub fn with_project_store_root(mut self, store_root: impl Into<PathBuf>) -> Self {
        self.extra_project_store_roots.push(store_root.into());
        self
    }

    pub fn with_workspace_preset(mut self, preset: NamedWorkspacePreset) -> Self {
        self.extra_presets.insert(preset.name.clone(), preset);
        self
    }

    fn is_trusted_project(&self, cwd: &Path) -> bool {
        matches!(
            self.project_trust.evaluate_resource_access(cwd),
            Ok(ProjectTrustEvaluation::Known(true))
        )
    }

    fn collect_store_roots_and_preset_map(&self) -> (Vec<PathBuf>, BTreeMap<PathBuf, String>) {
        let mut seen = BTreeSet::new();
        let mut store_roots = Vec::new();
        let mut cwd_to_preset_name = BTreeMap::new();

        let mut push_unique = |root: PathBuf| {
            let key = fs::canonicalize(&root).unwrap_or_else(|_| root.clone());
            if seen.insert(key) {
                store_roots.push(root);
            }
        };

        // 1. Global `<agent_dir>/schedule` store.
        push_unique(self.agent_dir.join("schedule"));

        // 2. Explicit project schedule roots supplied by host/tests.
        for root in &self.extra_project_store_roots {
            push_unique(root.clone());
        }

        // 3. Configured workspace presets (`<agent_dir>/workspaces.json` + programmatic presets)
        //    whose project root is trusted for `.pi` resource access.
        let mut presets: Vec<NamedWorkspacePreset> = self.extra_presets.values().cloned().collect();
        if let Ok(Some(doc)) =
            WorkspacesDocument::load_file(&self.agent_dir.join(WORKSPACES_FILE_NAME))
        {
            presets.extend(doc.workspaces().iter().cloned());
        }
        for preset in presets {
            if let Ok(cwd) = resolve_preset_cwd(&preset, &self.agent_dir) {
                cwd_to_preset_name
                    .entry(cwd.clone())
                    .or_insert_with(|| preset.name.clone());
                if self.is_trusted_project(&cwd) {
                    push_unique(cwd.join(".pi").join("schedule"));
                }
            }
        }

        // 4. Optional startup `configured_cwd` if trusted.
        if let Some(ref cwd) = self.configured_cwd
            && cwd.is_dir()
            && self.is_trusted_project(cwd)
        {
            push_unique(cwd.join(".pi").join("schedule"));
        }

        (store_roots, cwd_to_preset_name)
    }
}

impl DueTimerSource for CodingTimerSource {
    fn claim_due(&self, now_ms: i64) -> Result<Vec<DueTimerJob>, DaemonError> {
        let (store_roots, cwd_to_preset_name) = self.collect_store_roots_and_preset_map();
        let mut due_jobs = Vec::new();

        for root in store_roots {
            let claims = pi_plugin_schedule::claim_due_jobs(&root, now_ms).map_err(|err| {
                DaemonError::TransientStorage(format!(
                    "failed claiming due schedule jobs from {}: {err}",
                    root.display()
                ))
            })?;
            for claim in claims {
                let job_id = claim.job.id.clone();
                let job_name = claim.job.name.clone();
                let prompt = claim.job.prompt.clone();
                let run_id = claim.run.id.clone();
                let scheduled_at_ms = claim.run.scheduled_at;
                let chain_depth = claim.job.chain_depth;
                let canonical_job_cwd =
                    fs::canonicalize(&claim.job.cwd).unwrap_or_else(|_| claim.job.cwd.clone());
                let workspace_hint = cwd_to_preset_name.get(&canonical_job_cwd).cloned();

                due_jobs.push(
                    DueTimerJob::new(run_id, job_id, job_name, prompt)
                        .with_workspace_hint(workspace_hint)
                        .with_chain_depth(chain_depth)
                        .with_scheduled_at_ms(scheduled_at_ms)
                        .with_on_settle(move |outcome: TimerRunOutcome| {
                            let status = if outcome.timed_out {
                                pi_plugin_schedule::Status::TimedOut
                            } else if outcome.aborted {
                                pi_plugin_schedule::Status::Aborted
                            } else if outcome.error.is_some() {
                                pi_plugin_schedule::Status::Failed
                            } else {
                                pi_plugin_schedule::Status::Completed
                            };
                            claim
                                .finish(
                                    status,
                                    outcome.finished_at_ms,
                                    outcome.session_id,
                                    outcome.output,
                                    outcome.error,
                                )
                                .map_err(|err| {
                                    DaemonError::TransientStorage(format!(
                                        "failed settling schedule run record: {err}"
                                    ))
                                })
                        }),
                );
            }
        }

        Ok(due_jobs)
    }
}
