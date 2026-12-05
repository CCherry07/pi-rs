#![forbid(unsafe_code)]
//! Coding workspace value types, durable metadata codecs, and [`CodingContextExt`].

mod codec;
mod context;
#[cfg(feature = "session")]
mod session;
mod spec;

pub use codec::{
    AGENT_DIR_ENV_KEY, CodingHostContext, PROJECT_TRUSTED_ENV_KEY, WORKSPACE_METADATA_KEY,
    WORKSPACE_WIRE_CWD_KEY, attach_coding_environment, coding_environment, decode_wire_cwd,
    decode_workspace_from_header_parts, decode_workspace_metadata_raw, encode_wire_cwd,
    encode_workspace_metadata, encode_workspace_metadata_value, insert_workspace_metadata,
    workspace_environment,
};
pub use context::{CodingContextExt, MissingWorkspaceError};
#[cfg(feature = "plugin")]
pub use context::{
    coding_prepare_context, standalone_command_context, standalone_tool_context,
    standalone_tool_context_in,
};
#[cfg(feature = "session")]
pub use session::{CreateSessionOptionsWorkspaceExt, SessionHeaderWorkspaceExt};
pub use spec::{
    WorkspaceError, WorkspaceRoot, WorkspaceRootId, WorkspaceRootOwnership, WorkspaceSnapshot,
    WorkspaceSpec,
};
