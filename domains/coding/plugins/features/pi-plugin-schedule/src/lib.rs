#![forbid(unsafe_code)]

mod interface;
mod presentation;
mod runtime;
mod schedule;
mod store;

pub use presentation::SchedulePresenter;
pub use schedule::Schedule;
pub use store::{Claim, Job, Run, Status, claim_due_jobs};

pub const FOLLOW_UP_DEPTH_METADATA_KEY: &str = "pi-rs.followup-depth";

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FollowUpLimits {
    pub min_delay_seconds: u64,
    pub max_chain_depth: u32,
}

impl Default for FollowUpLimits {
    fn default() -> Self {
        Self {
            min_delay_seconds: 30,
            max_chain_depth: 8,
        }
    }
}

use std::path::{Path, PathBuf};
use std::sync::Arc;

use pi_core::PluginId;
use pi_plugin::{Plugin, RegisterContext};
pub(crate) use pi_utils::time::unix_timestamp_ms as now_ms;

use pi_plugin::{PluginError, SessionPluginContext, SessionShutdownEvent, SessionStartEvent};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Invalid(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Context(#[from] pi_plugin::PluginContextError),
}

pub type Result<T> = std::result::Result<T, Error>;

/// Construction is side-effect free. Project schedules are visible only when
/// the host's existing project-trust decision allows project resources.
#[derive(Debug, Clone)]
pub struct ScheduleOptions {
    cwd: PathBuf,
    global: PathBuf,
    project: Option<PathBuf>,
    follow_up_limits: FollowUpLimits,
    daemon_socket_probe: Option<PathBuf>,
}

impl ScheduleOptions {
    pub fn new(cwd: &Path, agent_dir: &Path, project_trusted: bool) -> Self {
        Self {
            cwd: cwd.to_path_buf(),
            global: agent_dir.join("schedule"),
            project: project_trusted.then(|| cwd.join(".pi/schedule")),
            follow_up_limits: FollowUpLimits::default(),
            daemon_socket_probe: None,
        }
    }

    pub fn with_daemon_socket_probe(mut self, path: PathBuf) -> Self {
        self.daemon_socket_probe = Some(path);
        self
    }

    pub fn with_follow_up_limits(mut self, limits: FollowUpLimits) -> Self {
        self.follow_up_limits = limits;
        self
    }

    pub fn follow_up_limits(&self) -> FollowUpLimits {
        self.follow_up_limits
    }

    pub fn daemon_socket_probe(&self) -> Option<&Path> {
        self.daemon_socket_probe.as_deref()
    }

    pub fn global_store_root(&self) -> &Path {
        &self.global
    }

    pub fn project_store_root(&self) -> Option<&Path> {
        self.project.as_deref()
    }

    fn store(&self, scope: interface::Scope) -> Result<store::Store> {
        let path = match scope {
            interface::Scope::Global => &self.global,
            interface::Scope::Project => self
                .project
                .as_ref()
                .ok_or_else(|| Error::Invalid("project schedules require project trust".into()))?,
        };
        Ok(store::Store::new(path.clone()))
    }
}

pub struct SchedulePlugin {
    options: ScheduleOptions,
    scheduler: runtime::Scheduler,
}

impl SchedulePlugin {
    pub fn new(options: ScheduleOptions) -> Self {
        Self {
            scheduler: runtime::Scheduler::new(options.clone()),
            options,
        }
    }
}

#[pi_plugin::plugin]
impl Plugin for SchedulePlugin {
    fn id(&self) -> PluginId {
        PluginId::new("schedule")
    }

    fn register(&self, context: &mut RegisterContext<'_>) -> pi_plugin::Result<()> {
        context.register_tool(Arc::new(interface::ScheduleTool::new(self.options.clone())))?;
        context.register_tool_presenter(Arc::new(SchedulePresenter));
        context.register_command(Arc::new(interface::ScheduleCommand::new(
            self.options.clone(),
        )))
    }
    async fn session_start(
        &self,
        context: &SessionPluginContext,
        event: &SessionStartEvent,
    ) -> std::result::Result<(), PluginError> {
        self.scheduler.session_start(context, event).await
    }
    async fn session_shutdown(
        &self,
        context: &SessionPluginContext,
        event: &SessionShutdownEvent,
    ) -> std::result::Result<(), PluginError> {
        self.scheduler.session_shutdown(context, event).await
    }
}
