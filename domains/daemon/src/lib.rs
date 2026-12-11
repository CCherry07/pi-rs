#![forbid(unsafe_code)]
#![warn(unreachable_pub)]

//! Always-On Daemon domain (`pi-daemon`), composing the domain-neutral
//! [`pi_daemon_kernel`] primitives with the [`pi_coding`] host runner,
//! lazy Git worktrees, and unattended tool confinement.

pub mod host;

pub use host::{
    ActiveDaemonSessionInfo, CodingDaemonSessionRunner, CodingTimerSource,
    DEFAULT_DAEMON_SESSION_IDLE_TTL, DaemonClaimOutcome, DaemonSessionRunner, ManagedWorktree,
    ManagedWorktreeService, WORKSPACE_ENTER_TOOL_NAME, WorkspaceEnterMode, WorkspaceEnterTool,
};
pub use pi_daemon_kernel::*;
