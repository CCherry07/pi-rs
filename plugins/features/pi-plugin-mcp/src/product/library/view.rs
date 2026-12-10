//! Immutable context, host selection inputs, and frozen generation-bound views for [`McpLibrary`].

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use super::selection::ToolSelectionReader;
use super::{Entry, McpServerReadiness};
use crate::McpClientAuth;

#[derive(Clone)]
pub(super) struct LibraryContext {
    pub(super) agent_dir: PathBuf,
    pub(super) cwd: Option<PathBuf>,
    pub(super) trusted: bool,
    pub(super) register_tool_search: bool,
    pub(super) register_management: bool,
    pub(super) shared_oncall_only: bool,
    pub(super) client_auth: McpClientAuth,
    pub(super) oauth_host: Arc<dyn crate::McpOAuthHost>,
    pub(super) allow_command_values: bool,
    pub(super) include_configured_servers: bool,
    pub(super) extension_servers: Vec<Entry>,
}

/// Unprepared host-supplied tool-selection intent and history.
/// Never mutated or cleared when preparing strict or supervised generations.
#[derive(Clone, Default)]
pub(super) struct SelectionInputs {
    pub(super) preserved: Vec<String>,
    pub(super) candidates: Vec<String>,
    pub(super) reader: Option<ToolSelectionReader>,
}

/// Frozen selection allowance and diagnostics derived for one supervised generation.
#[derive(Clone, Default)]
pub(super) struct SelectionActivation {
    pub(super) candidates: Vec<String>,
    pub(super) reader: Option<ToolSelectionReader>,
    pub(super) ambiguities: usize,
    pub(super) denied_count: usize,
}

/// Immutable state bound to one prepared generation.
/// Replacing `Option<Arc<PreparedLibraryView>>` atomically resets every generation-local field.
#[derive(Clone, Default)]
pub(super) struct PreparedLibraryView {
    // Executable objects must never keep the live session's supervisor alive.
    pub(super) generation: Option<crate::WeakMcpGenerationReadiness>,
    pub(super) server_readiness: BTreeMap<String, McpServerReadiness>,
    pub(super) server_directory: Option<String>,
    pub(super) pending_direct: Vec<String>,
    pub(super) extension_override_notices: Vec<String>,
    pub(super) selection: SelectionActivation,
}

impl PreparedLibraryView {
    pub(super) fn strict(extension_override_notices: Vec<String>) -> Self {
        Self {
            extension_override_notices,
            ..Self::default()
        }
    }
}
