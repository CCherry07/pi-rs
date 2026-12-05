#![forbid(unsafe_code)]
#![warn(unreachable_pub)]

//! Programmable Coding workspace plugin (`pi.workspace`).
//!
//! Grounds an otherwise diskless `pi::Agent` or `pi-coding` session in one or more
//! repository directories with:
//! - Configurable path confinement (`confine_to_roots`) blocking `../` and symlink escapes;
//! - Repository context discovery (`AGENTS.md`, `CLAUDE.md`) and `<cwd>` / multi-root prompt injection;
//! - Tiered workspace-bound toolsets (`ContextOnly`, `ReadOnly`, `ReadWrite`);
//! - Pure-data `workspace.json` schemas (`GlobalWorkspaceDocument` & `ProjectWorkspaceDocument`).

mod config;
mod context;
mod plugin;
mod tools;

pub use config::{
    GlobalWorkspaceDocument, NamedWorkspacePreset, ProjectWorkspaceDocument, WorkspaceAccessMode,
    WorkspaceConfig, WorkspaceConfigError, WorkspaceContextFile, WorkspaceRootEntry,
    build_workspace_spec,
};
pub use context::discover_workspace_context_files;
pub use pi_core::{
    WorkspaceError, WorkspaceRoot, WorkspaceRootId, WorkspaceRootOwnership, WorkspaceSnapshot,
    WorkspaceSpec,
};
pub use plugin::{WorkspacePlugin, WorkspacePromptPlugin};
pub use tools::WorkspacePathGuard;
