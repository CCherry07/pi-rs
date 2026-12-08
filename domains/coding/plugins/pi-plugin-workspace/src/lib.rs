#![forbid(unsafe_code)]
#![warn(unreachable_pub)]

//! Programmable Coding workspace plugin (`pi.workspace`).
//!
//! Grounds an otherwise diskless `pi::Agent` or `pi-coding` session in one or more
//! repository directories with:
//! - Configurable path confinement (`confine_to_roots`) blocking `../` and symlink escapes;
//! - Repository context discovery (`AGENTS.md`, `CLAUDE.md`) and `<cwd>` / multi-root prompt injection;
//! - Tiered workspace-bound toolsets (`ContextOnly`, `ReadOnly`, `ReadWrite`);
//! - Pure-data schemas for global `<agent_dir>/workspaces.json` documents (`WorkspacesDocument`).

mod command;
mod config;
mod confinement;
mod context;
mod plugin;
mod schema;
mod tools;

pub use config::{
    LoadedPresetSettings, NamedWorkspacePreset, WORKSPACE_CONFINE_METADATA_KEY,
    WORKSPACE_PRESET_METADATA_KEY, WORKSPACES_FILE_NAME, WorkspaceAccessMode, WorkspaceConfig,
    WorkspaceConfigError, WorkspaceContextFile, WorkspaceRootEntry, WorkspacesDocument,
    build_workspace_spec, load_preset_settings, parse_workspace_preset_metadata,
    resolve_preset_cwd, resolve_preset_instructions, resolve_preset_spec,
    workspace_preset_metadata, workspace_session_directory_name,
};
pub use context::discover_workspace_context_files;
pub use pi_workspace::{
    AGENT_DIR_ENV_KEY, CodingContextExt, CodingHostContext, MissingWorkspaceError,
    PROJECT_TRUSTED_ENV_KEY, WORKSPACE_METADATA_KEY, WORKSPACE_WIRE_CWD_KEY, WorkspaceError,
    WorkspaceRoot, WorkspaceRootId, WorkspaceRootOwnership, WorkspaceSnapshot, WorkspaceSpec,
    attach_coding_environment, coding_environment, coding_prepare_context, decode_wire_cwd,
    decode_workspace_from_header_parts, decode_workspace_metadata_raw, encode_wire_cwd,
    encode_workspace_metadata, encode_workspace_metadata_value, insert_workspace_metadata,
    standalone_command_context, standalone_tool_context, standalone_tool_context_in,
    workspace_environment,
};
pub use plugin::{WorkspacePlugin, WorkspacePromptPlugin};
pub use schema::{WORKSPACES_SCHEMA_FILE_NAME, workspaces_json_schema};
pub use tools::WorkspacePathGuard;
