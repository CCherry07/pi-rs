use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use pi_core::{WorkspaceRoot, WorkspaceRootId, WorkspaceSpec};
use serde::{Deserialize, Serialize};

/// Tool registration tier for [`crate::WorkspacePlugin`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WorkspaceAccessMode {
    /// Injects workspace directory and context instructions without registering tools.
    #[default]
    ContextOnly,
    /// Registers workspace-bound read-only exploration tools (`read`, `grep`, `find`, `ls`).
    ReadOnly,
    /// Registers workspace-bound read/write tools (`read`, `write`, `edit`, `grep`, `find`, `ls`).
    ReadWrite,
}

/// Additional named directory root declared in code, CLI `--add-dir`, or `workspace.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceRootEntry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub path: PathBuf,
}

impl WorkspaceRootEntry {
    pub fn new(name: impl Into<String>, path: impl Into<PathBuf>) -> Self {
        let name = name.into();
        Self {
            name: (!name.trim().is_empty()).then_some(name),
            path: path.into(),
        }
    }

    pub fn from_path(path: impl Into<PathBuf>) -> Self {
        Self {
            name: None,
            path: path.into(),
        }
    }
}

/// Pure in-memory or pre-loaded instruction file (`AGENTS.md` / `CLAUDE.md`) attached to a workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceContextFile {
    pub path: PathBuf,
    pub content: String,
}

/// Project-scoped `<cwd>/.pi/workspace.json` schema.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProjectWorkspaceDocument {
    #[serde(default)]
    pub roots: Vec<WorkspaceRootEntry>,
    #[serde(default)]
    pub confine_to_roots: Option<bool>,
}

impl ProjectWorkspaceDocument {
    pub fn parse_json(raw: &str) -> Result<Self, WorkspaceConfigError> {
        serde_json::from_str(raw)
            .map_err(|error| WorkspaceConfigError::InvalidJson(error.to_string()))
    }
}

/// One named preset inside `~/.pi/agent/workspace.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NamedWorkspacePreset {
    pub cwd: PathBuf,
    #[serde(default)]
    pub roots: Vec<WorkspaceRootEntry>,
    #[serde(default)]
    pub confine_to_roots: bool,
}

/// Global `<agent_dir>/workspace.json` schema defining named multi-repo workspace presets.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GlobalWorkspaceDocument {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_workspace: Option<String>,
    #[serde(default)]
    pub workspaces: BTreeMap<String, NamedWorkspacePreset>,
}

impl GlobalWorkspaceDocument {
    pub fn parse_json(raw: &str) -> Result<Self, WorkspaceConfigError> {
        serde_json::from_str(raw)
            .map_err(|error| WorkspaceConfigError::InvalidJson(error.to_string()))
    }

    pub fn preset(&self, name: &str) -> Result<&NamedWorkspacePreset, WorkspaceConfigError> {
        self.workspaces
            .get(name)
            .ok_or_else(|| WorkspaceConfigError::UnknownPreset(name.to_owned()))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WorkspaceConfigError {
    #[error("invalid workspace.json: {0}")]
    InvalidJson(String),
    #[error("unknown workspace preset '{0}' in workspace.json")]
    UnknownPreset(String),
    #[error("{0}")]
    InvalidSpec(String),
}

/// Pure programmable configuration for [`crate::WorkspacePlugin`].
#[derive(Debug, Clone)]
pub struct WorkspaceConfig {
    /// Explicit workspace specification. `None` inherits the runtime generation's `WorkspaceSnapshot`.
    pub workspace: Option<WorkspaceSpec>,
    pub primary_cwd: Option<PathBuf>,
    pub additional_roots: Vec<WorkspaceRootEntry>,
    pub access_mode: WorkspaceAccessMode,
    pub confine_to_roots: bool,
    pub enable_bash: bool,
    pub discover_context_files: bool,
    pub inline_context_files: Vec<WorkspaceContextFile>,
    pub inject_single_root_cwd: bool,
    pub register_command: bool,
}

impl Default for WorkspaceConfig {
    fn default() -> Self {
        Self {
            workspace: None,
            primary_cwd: None,
            additional_roots: Vec::new(),
            access_mode: WorkspaceAccessMode::ContextOnly,
            confine_to_roots: false,
            enable_bash: false,
            discover_context_files: false,
            inline_context_files: Vec::new(),
            inject_single_root_cwd: false,
            register_command: false,
        }
    }
}

impl WorkspaceConfig {
    pub fn local(cwd: impl Into<PathBuf>) -> Self {
        Self {
            primary_cwd: Some(cwd.into()),
            inject_single_root_cwd: true,
            ..Self::default()
        }
    }

    pub fn from_spec(spec: WorkspaceSpec) -> Self {
        Self {
            workspace: Some(spec),
            inject_single_root_cwd: true,
            ..Self::default()
        }
    }

    pub(crate) fn resolve_explicit_spec(
        &self,
    ) -> Result<Option<WorkspaceSpec>, WorkspaceConfigError> {
        if let Some(spec) = &self.workspace {
            if self.additional_roots.is_empty() {
                return Ok(Some(spec.clone()));
            }
            let mut entries: Vec<WorkspaceRootEntry> = spec
                .roots()
                .iter()
                .filter(|root| root.id != *spec.primary_root_id())
                .map(|root| WorkspaceRootEntry::new(root.name.clone(), root.path.clone()))
                .collect();
            entries.extend(self.additional_roots.iter().cloned());
            return build_workspace_spec(spec.cwd(), &entries).map(Some);
        }
        let Some(cwd) = &self.primary_cwd else {
            return Ok(None);
        };
        build_workspace_spec(cwd, &self.additional_roots).map(Some)
    }
}

/// Resolves a primary `cwd` plus supplemental [`WorkspaceRootEntry`] items into a validated [`WorkspaceSpec`].
pub fn build_workspace_spec(
    cwd: &Path,
    additional_roots: &[WorkspaceRootEntry],
) -> Result<WorkspaceSpec, WorkspaceConfigError> {
    let base_cwd = absolutize_against_current_dir(cwd);
    let primary_name = base_cwd
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.trim().is_empty())
        .unwrap_or("primary")
        .to_owned();

    let mut roots = vec![WorkspaceRoot::external(
        "primary",
        primary_name,
        base_cwd.clone(),
    )];
    let mut used_ids = HashSet::from(["primary".to_owned()]);
    let mut seen_paths = HashSet::from([canonical_or_lexical(&base_cwd)]);

    for (index, entry) in additional_roots.iter().enumerate() {
        if entry.path.as_os_str().is_empty() {
            return Err(WorkspaceConfigError::InvalidSpec(
                "workspace root path must not be empty".into(),
            ));
        }
        let resolved = if entry.path.is_absolute() {
            entry.path.clone()
        } else {
            base_cwd.join(&entry.path)
        };
        let comparable = canonical_or_lexical(&resolved);
        if !seen_paths.insert(comparable.clone()) {
            continue;
        }
        let default_label = comparable
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| !name.trim().is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("root-{}", index + 1));
        let display_name = entry
            .name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .unwrap_or(default_label);

        let base_id = sanitize_root_id(&display_name);
        let mut candidate_id = base_id.clone();
        let mut suffix = 2usize;
        while !used_ids.insert(candidate_id.clone()) {
            candidate_id = format!("{base_id}-{suffix}");
            suffix += 1;
        }
        roots.push(WorkspaceRoot::external(
            candidate_id,
            display_name,
            comparable,
        ));
    }

    WorkspaceSpec::new(roots, WorkspaceRootId::new("primary"), base_cwd)
        .map_err(|error| WorkspaceConfigError::InvalidSpec(error.to_string()))
}

fn sanitize_root_id(label: &str) -> String {
    let cleaned: String = label
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                ch.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('-');
    if trimmed.is_empty() {
        "root".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn absolutize_against_current_dir(path: &Path) -> PathBuf {
    if path.is_absolute() {
        canonical_or_lexical(path)
    } else if let Ok(current) = std::env::current_dir() {
        canonical_or_lexical(&current.join(path))
    } else {
        path.to_path_buf()
    }
}

pub(crate) fn canonical_or_lexical(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| lexical_clean(path))
}

pub(crate) fn lexical_clean(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir if out.file_name().is_some_and(|name| name != "..") => {
                out.pop();
            }
            std::path::Component::ParentDir if out.has_root() => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}
