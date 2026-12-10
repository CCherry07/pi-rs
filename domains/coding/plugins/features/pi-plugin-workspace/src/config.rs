use std::collections::HashSet;
use std::path::{Path, PathBuf};

use pi_workspace::{WorkspaceRoot, WorkspaceRootId, WorkspaceSpec};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value, value::RawValue};

/// File name under `<agent_dir>` (default `~/.pi/agent/workspaces.json`) storing the global workspace array.
pub const WORKSPACES_FILE_NAME: &str = "workspaces.json";

/// Session header metadata key storing the selected workspace preset name.
pub const WORKSPACE_PRESET_METADATA_KEY: &str = "pi-rs.workspace-preset";

/// Session header metadata key storing whether root confinement was enabled by the selected preset.
pub const WORKSPACE_CONFINE_METADATA_KEY: &str = "pi-rs.workspace-confine";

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

/// Additional named directory root declared in code, CLI `--add-dir`, or `workspaces.json`.
///
/// Accepts either `{ "name": "proto", "path": "../shared-proto", "description": "..." }` or a bare path string `"../shared-proto"`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceRootEntry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

impl<'de> Deserialize<'de> for WorkspaceRootEntry {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct RootObject {
            #[serde(default)]
            name: Option<String>,
            path: PathBuf,
            #[serde(default)]
            description: Option<String>,
        }

        #[derive(Deserialize)]
        #[serde(untagged)]
        enum RootRepr {
            Path(PathBuf),
            Object(RootObject),
        }

        match RootRepr::deserialize(deserializer)? {
            RootRepr::Path(path) => Ok(Self {
                name: None,
                path,
                description: None,
            }),
            RootRepr::Object(object) => Ok(Self {
                name: object.name,
                path: object.path,
                description: object
                    .description
                    .as_deref()
                    .map(str::trim)
                    .filter(|desc| !desc.is_empty())
                    .map(str::to_owned),
            }),
        }
    }
}

impl WorkspaceRootEntry {
    pub fn new(name: impl Into<String>, path: impl Into<PathBuf>) -> Self {
        let name = name.into();
        Self {
            name: (!name.trim().is_empty()).then_some(name),
            path: path.into(),
            description: None,
        }
    }

    pub fn from_path(path: impl Into<PathBuf>) -> Self {
        Self {
            name: None,
            path: path.into(),
            description: None,
        }
    }

    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        let description = description.into();
        let trimmed = description.trim();
        self.description = (!trimmed.is_empty()).then(|| trimmed.to_owned());
        self
    }
}

/// Pure in-memory or pre-loaded instruction file (`AGENTS.md` / `CLAUDE.md`) attached to a workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceContextFile {
    pub path: PathBuf,
    pub content: String,
}

/// One workspace entry inside `<agent_dir>/workspaces.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NamedWorkspacePreset {
    pub name: String,
    #[serde(rename = "primaryRoot")]
    pub cwd: PathBuf,
    #[serde(default)]
    pub roots: Vec<WorkspaceRootEntry>,
    #[serde(default)]
    pub confine_to_roots: bool,
    #[serde(default)]
    pub default: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions_file: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowlisted_build_commands: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings: Option<Map<String, Value>>,
}

/// Global `<agent_dir>/workspaces.json` schema: either a JSON array of named workspaces
/// or `{ "$schema"?: "...", "workspaces": [...] }`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorkspacesDocument {
    pub schema: Option<String>,
    pub workspaces: Vec<NamedWorkspacePreset>,
}

impl Serialize for WorkspacesDocument {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        if let Some(schema) = &self.schema {
            #[derive(Serialize)]
            struct Wrapped<'a> {
                #[serde(rename = "$schema")]
                schema: &'a str,
                workspaces: &'a [NamedWorkspacePreset],
            }
            Wrapped {
                schema,
                workspaces: &self.workspaces,
            }
            .serialize(serializer)
        } else {
            self.workspaces.serialize(serializer)
        }
    }
}

impl WorkspacesDocument {
    pub fn parse_json(raw: &str) -> Result<Self, WorkspaceConfigError> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct ObjectForm {
            #[serde(rename = "$schema", default)]
            schema: Option<String>,
            workspaces: Vec<NamedWorkspacePreset>,
        }

        let value: Value = serde_json::from_str(raw)
            .map_err(|error| WorkspaceConfigError::InvalidWorkspacesJson(error.to_string()))?;
        let (schema, mut workspaces) = if value.is_array() {
            let entries: Vec<NamedWorkspacePreset> = serde_json::from_value(value)
                .map_err(|error| WorkspaceConfigError::InvalidWorkspacesJson(error.to_string()))?;
            (None, entries)
        } else if value.is_object() {
            let object: ObjectForm = serde_json::from_value(value)
                .map_err(|error| WorkspaceConfigError::InvalidWorkspacesJson(error.to_string()))?;
            (object.schema, object.workspaces)
        } else {
            return Err(WorkspaceConfigError::InvalidWorkspacesJson(
                "top-level value must be a JSON array or an object containing \"workspaces\""
                    .into(),
            ));
        };
        let mut seen_names = HashSet::with_capacity(workspaces.len());
        let mut default_count = 0usize;
        for entry in &mut workspaces {
            let trimmed_name = entry.name.trim();
            if trimmed_name.is_empty() {
                return Err(WorkspaceConfigError::InvalidWorkspacesJson(
                    "workspace entry name must not be empty".into(),
                ));
            }
            entry.name = trimmed_name.to_owned();
            if !seen_names.insert(entry.name.clone()) {
                return Err(WorkspaceConfigError::InvalidWorkspacesJson(format!(
                    "duplicate workspace name '{}'",
                    entry.name
                )));
            }
            if entry.cwd.as_os_str().is_empty() {
                return Err(WorkspaceConfigError::InvalidWorkspacesJson(format!(
                    "workspace '{}' primaryRoot must not be empty",
                    entry.name
                )));
            }
            if entry.default {
                default_count += 1;
            }
            entry.description = entry
                .description
                .as_deref()
                .map(str::trim)
                .filter(|desc| !desc.is_empty())
                .map(str::to_owned);
            entry.instructions = entry
                .instructions
                .as_deref()
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_owned);
            entry.instructions_file = entry
                .instructions_file
                .take()
                .filter(|path| !path.as_os_str().is_empty());
            entry.base_ref = entry
                .base_ref
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned);
            entry.allowlisted_build_commands = entry
                .allowlisted_build_commands
                .drain(..)
                .map(|cmd| cmd.trim().to_owned())
                .filter(|cmd| !cmd.is_empty())
                .collect();
        }
        if default_count > 1 {
            return Err(WorkspaceConfigError::InvalidWorkspacesJson(
                "at most one workspace may be marked as default".into(),
            ));
        }
        Ok(Self { schema, workspaces })
    }

    /// Loads `<agent_dir>/workspaces.json`, returning `Ok(None)` when the file does not exist.
    pub fn load_file(path: &Path) -> Result<Option<Self>, WorkspaceConfigError> {
        match std::fs::read_to_string(path) {
            Ok(raw) => Self::parse_json(&raw).map(Some),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(WorkspaceConfigError::ReadFailed {
                path: path.to_path_buf(),
                message: error.to_string(),
            }),
        }
    }

    pub fn workspaces(&self) -> &[NamedWorkspacePreset] {
        &self.workspaces
    }

    pub fn get(&self, name: &str) -> Option<&NamedWorkspacePreset> {
        self.workspaces.iter().find(|entry| entry.name == name)
    }

    pub fn default_workspace(&self) -> Option<&NamedWorkspacePreset> {
        self.workspaces.iter().find(|entry| entry.default)
    }

    /// Resolves a workspace by exact name, or `"default"` to the entry marked `"default": true`.
    pub fn resolve(&self, requested: &str) -> Result<&NamedWorkspacePreset, WorkspaceConfigError> {
        if let Some(entry) = self.get(requested) {
            return Ok(entry);
        }
        if requested == "default" {
            return self
                .default_workspace()
                .ok_or(WorkspaceConfigError::NoDefaultWorkspace);
        }
        Err(WorkspaceConfigError::UnknownPreset(requested.to_owned()))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WorkspaceConfigError {
    #[error("invalid workspaces.json: {0}")]
    InvalidWorkspacesJson(String),
    #[error("failed to read {}: {message}", path.display())]
    ReadFailed { path: PathBuf, message: String },
    #[error("unknown workspace '{0}' in workspaces.json")]
    UnknownPreset(String),
    #[error("workspaces.json has no entry marked with \"default\": true")]
    NoDefaultWorkspace,
    #[error("cannot access workspace '{name}' cwd {}: {message}", path.display())]
    InaccessibleCwd {
        name: String,
        path: PathBuf,
        message: String,
    },
    #[error("{0}")]
    InvalidSpec(String),
}

/// Encodes a workspace preset name into a single-segment Pi-compatible session bucket
/// directory name under `<agent_dir>/sessions/` (e.g. `"--workspace-review--"`).
///
/// Safe alphanumeric/`-`/`_` names stay human-readable verbatim; names containing spaces,
/// path separators, dots, or other punctuation are sanitized and suffixed with a short
/// deterministic hash to guarantee filesystem safety without collisions.
pub fn workspace_session_directory_name(preset_name: &str) -> String {
    let trimmed = preset_name.trim();
    let is_plain_safe = !trimmed.is_empty()
        && trimmed
            .chars()
            .all(|ch| ch.is_alphanumeric() || ch == '-' || ch == '_');
    if is_plain_safe {
        return format!("--workspace-{trimmed}--");
    }

    let mut sanitized = String::with_capacity(trimmed.len());
    let mut prev_dash = false;
    for ch in trimmed.chars() {
        if ch.is_alphanumeric() || ch == '_' {
            sanitized.push(ch);
            prev_dash = false;
        } else if !prev_dash {
            sanitized.push('-');
            prev_dash = true;
        }
    }
    let stem = sanitized.trim_matches('-');
    let stem = if stem.is_empty() { "preset" } else { stem };
    let hash = fnv1a_32(trimmed.as_bytes());
    format!("--workspace-{stem}-{hash:08x}--")
}

fn fnv1a_32(bytes: &[u8]) -> u32 {
    let mut hash = 0x811c_9dc5u32;
    for &byte in bytes {
        hash ^= u32::from(byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
}

/// Builds session header metadata fields recording an active workspace preset.
pub fn workspace_preset_metadata(name: &str, confine_to_roots: bool) -> Map<String, Value> {
    let mut metadata = Map::new();
    metadata.insert(
        WORKSPACE_PRESET_METADATA_KEY.to_owned(),
        Value::String(name.to_owned()),
    );
    if confine_to_roots {
        metadata.insert(WORKSPACE_CONFINE_METADATA_KEY.to_owned(), Value::Bool(true));
    }
    metadata
}

/// Extracts `(preset_name, confine_to_roots)` from raw session header metadata JSON.
pub fn parse_workspace_preset_metadata(raw: Option<&RawValue>) -> (Option<String>, bool) {
    let Some(raw) = raw else {
        return (None, false);
    };
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(raw.get()) else {
        return (None, false);
    };
    let preset = map
        .get(WORKSPACE_PRESET_METADATA_KEY)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned);
    let confine = map
        .get(WORKSPACE_CONFINE_METADATA_KEY)
        .and_then(Value::as_bool)
        .unwrap_or(false);
    (preset, confine)
}

/// Loaded inline `settings` object and backing file path for a named workspace preset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedPresetSettings {
    pub path: PathBuf,
    pub settings: Map<String, Value>,
}

/// Loads the inline `settings` object (defaulting to an empty map when omitted) and
/// backing file path for `preset_name` from `<agent_dir>/workspaces.json`, returning
/// `Ok(None)` only when `workspaces.json` does not exist.
pub fn load_preset_settings(
    agent_dir: &Path,
    preset_name: &str,
) -> Result<Option<LoadedPresetSettings>, WorkspaceConfigError> {
    let path = agent_dir.join(WORKSPACES_FILE_NAME);
    let Some(doc) = WorkspacesDocument::load_file(&path)? else {
        return Ok(None);
    };
    let preset = doc.resolve(preset_name)?;
    Ok(Some(LoadedPresetSettings {
        path,
        settings: preset.settings.clone().unwrap_or_default(),
    }))
}

/// Resolves and canonicalizes the primary working directory of a [`NamedWorkspacePreset`].
pub fn resolve_preset_cwd(
    preset: &NamedWorkspacePreset,
    base_dir: &Path,
) -> Result<PathBuf, WorkspaceConfigError> {
    let expanded = expand_tilde_path(&preset.cwd);
    let resolved = if expanded.is_absolute() {
        expanded
    } else {
        base_dir.join(expanded)
    };
    let canonical = std::fs::canonicalize(&resolved).map_err(|error| {
        WorkspaceConfigError::InaccessibleCwd {
            name: preset.name.clone(),
            path: resolved.clone(),
            message: error.to_string(),
        }
    })?;
    if !canonical.is_dir() {
        return Err(WorkspaceConfigError::InaccessibleCwd {
            name: preset.name.clone(),
            path: canonical,
            message: "path is not a directory".into(),
        });
    }
    Ok(canonical)
}

/// Resolves a [`NamedWorkspacePreset`] into a validated multi-root [`WorkspaceSpec`].
pub fn resolve_preset_spec(
    preset: &NamedWorkspacePreset,
    base_dir: &Path,
) -> Result<WorkspaceSpec, WorkspaceConfigError> {
    let cwd = resolve_preset_cwd(preset, base_dir)?;
    let mut entries = Vec::with_capacity(preset.roots.len());
    for root in &preset.roots {
        let expanded = expand_tilde_path(&root.path);
        let resolved = if expanded.is_absolute() {
            expanded
        } else {
            cwd.join(expanded)
        };
        entries.push(WorkspaceRootEntry {
            name: root.name.clone(),
            path: resolved,
            description: root.description.clone(),
        });
    }
    build_workspace_spec(&cwd, &entries)
}

/// Resolves workspace-level `instructionsFile` and inline `instructions` for a [`NamedWorkspacePreset`].
///
/// Relative `instructionsFile` paths resolve against `base_dir` (typically `<agent_dir>`) after `~` expansion.
/// Returns `(resolved_instructions, optional_read_warning)` so missing or unreadable files emit a diagnostic
/// without aborting session startup.
pub fn resolve_preset_instructions(
    preset: &NamedWorkspacePreset,
    base_dir: &Path,
) -> (Option<WorkspaceContextFile>, Option<(PathBuf, String)>) {
    let mut parts = Vec::new();
    let mut source_path = None;
    let mut warning = None;

    if let Some(instructions_file) = &preset.instructions_file {
        let expanded = expand_tilde_path(instructions_file);
        let resolved = if expanded.is_absolute() {
            expanded
        } else {
            base_dir.join(expanded)
        };
        match std::fs::read_to_string(&resolved) {
            Ok(raw) => {
                let content = raw
                    .strip_prefix('\u{feff}')
                    .unwrap_or(&raw)
                    .trim()
                    .to_owned();
                if !content.is_empty() {
                    source_path = Some(resolved);
                    parts.push(content);
                }
            }
            Err(error) => {
                warning = Some((resolved, error.to_string()));
            }
        }
    }

    if let Some(inline) = preset
        .instructions
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        parts.push(inline.to_owned());
    }

    if parts.is_empty() {
        return (None, warning);
    }

    let path = source_path.unwrap_or_else(|| base_dir.join(WORKSPACES_FILE_NAME));
    (
        Some(WorkspaceContextFile {
            path,
            content: parts.join("\n\n"),
        }),
        warning,
    )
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
    /// Lazily injects supplemental root `AGENTS.md` / `CLAUDE.md` files on first tool access.
    pub lazy_root_context_files: bool,
    pub inline_context_files: Vec<WorkspaceContextFile>,
    pub inject_single_root_cwd: bool,
    pub register_command: bool,
    /// Name of the active workspace preset (when loaded from `workspaces.json`).
    pub active_workspace_name: Option<String>,
    /// Human-readable description of the active workspace preset, when present.
    pub active_workspace_description: Option<String>,
    /// Workspace-level cross-repo instructions loaded from `workspaces.json`.
    pub workspace_instructions: Option<WorkspaceContextFile>,
    /// Inline `settings` snapshot of the active workspace preset, when present.
    pub active_workspace_settings: Option<Map<String, Value>>,
    /// Path to `<agent_dir>/workspaces.json` used by `/workspace` to list and switch presets.
    pub workspaces_file: Option<PathBuf>,
    /// Generation-local workspace catalog snapshot used for `/workspace` tab completions.
    pub configured_workspaces: Vec<NamedWorkspacePreset>,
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
            lazy_root_context_files: false,
            inline_context_files: Vec::new(),
            inject_single_root_cwd: false,
            register_command: false,
            active_workspace_name: None,
            active_workspace_description: None,
            workspace_instructions: None,
            active_workspace_settings: None,
            workspaces_file: None,
            configured_workspaces: Vec::new(),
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
                .map(|root| {
                    let mut entry = WorkspaceRootEntry::new(root.name.clone(), root.path.clone());
                    if let Some(description) = &root.description {
                        entry = entry.with_description(description.clone());
                    }
                    entry
                })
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

    let primary_comparable = canonical_or_lexical(&base_cwd);
    let mut roots = vec![WorkspaceRoot::external(
        "primary",
        primary_name,
        base_cwd.clone(),
    )];
    let mut used_ids = HashSet::from(["primary".to_owned()]);
    let mut seen_paths = HashSet::from([primary_comparable.clone()]);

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
            if comparable == primary_comparable {
                if let Some(name) = entry
                    .name
                    .as_deref()
                    .map(str::trim)
                    .filter(|name| !name.is_empty())
                {
                    roots[0].name = name.to_owned();
                }
                if let Some(description) = entry
                    .description
                    .as_deref()
                    .map(str::trim)
                    .filter(|desc| !desc.is_empty())
                {
                    roots[0].description = Some(description.to_owned());
                }
            }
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
        let mut root = WorkspaceRoot::external(candidate_id, display_name, comparable);
        if let Some(description) = &entry.description {
            root = root.with_description(description.clone());
        }
        roots.push(root);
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

pub(crate) fn expand_tilde_path(path: &Path) -> PathBuf {
    let raw = path.to_string_lossy();
    if let Some(home) = home_dir() {
        if raw == "~" {
            return home;
        }
        if let Some(relative) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\")) {
            return home.join(relative);
        }
    }
    path.to_path_buf()
}

pub(crate) fn compact_home_path(path: &Path) -> String {
    let display = path.display().to_string();
    if let Some(home) = home_dir() {
        let home_str = home.display().to_string();
        let home_trimmed = home_str.trim_end_matches(['/', '\\']);
        if !home_trimmed.is_empty() {
            if display == home_trimmed {
                return "~".to_owned();
            }
            if let Some(rest) = display.strip_prefix(home_trimmed)
                && (rest.starts_with('/') || rest.starts_with('\\'))
            {
                return format!("~{rest}");
            }
        }
    }
    display
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspaces_json_parses_array_string_and_object_roots_and_default_flag() {
        let doc = WorkspacesDocument::parse_json(
            r#"[
                {
                    "name": "  frontend  ",
                    "primaryRoot": "/repos/web",
                    "roots": [
                        "../shared-ui",
                        { "name": "api", "path": "../api" }
                    ],
                    "confineToRoots": true,
                    "default": true,
                    "description": "  Web app + shared UI  "
                },
                {
                    "name": "backend",
                    "primaryRoot": "/repos/backend"
                }
            ]"#,
        )
        .unwrap();

        assert_eq!(doc.workspaces().len(), 2);
        let fe = doc.resolve("default").unwrap();
        assert_eq!(fe.name, "frontend");
        assert_eq!(fe.cwd, PathBuf::from("/repos/web"));
        assert!(fe.confine_to_roots);
        assert!(fe.default);
        assert_eq!(fe.description.as_deref(), Some("Web app + shared UI"));
        assert_eq!(
            fe.roots,
            vec![
                WorkspaceRootEntry::from_path("../shared-ui"),
                WorkspaceRootEntry::new("api", "../api"),
            ]
        );
        assert_eq!(doc.resolve("backend").unwrap().name, "backend");
        assert!(matches!(
            doc.resolve("missing"),
            Err(WorkspaceConfigError::UnknownPreset(name)) if name == "missing"
        ));
    }

    #[test]
    fn workspaces_json_rejects_non_array_duplicates_empty_names_and_multiple_defaults() {
        // Legacy object map format is intentionally rejected.
        assert!(WorkspacesDocument::parse_json(r#"{"workspaces":{}}"#).is_err());

        // Empty name.
        assert!(
            WorkspacesDocument::parse_json(r#"[{"name":"   ","primaryRoot":"/tmp"}]"#)
                .unwrap_err()
                .to_string()
                .contains("name must not be empty")
        );

        // Duplicate name.
        assert!(
            WorkspacesDocument::parse_json(
                r#"[{"name":"app","primaryRoot":"/a"},{"name":"app","primaryRoot":"/b"}]"#
            )
            .unwrap_err()
            .to_string()
            .contains("duplicate workspace name")
        );

        // Multiple defaults.
        assert!(
            WorkspacesDocument::parse_json(
                r#"[{"name":"a","primaryRoot":"/a","default":true},{"name":"b","primaryRoot":"/b","default":true}]"#
            )
            .unwrap_err()
            .to_string()
            .contains("at most one workspace may be marked as default")
        );

        // Unknown field (including legacy `cwd`).
        assert!(
            WorkspacesDocument::parse_json(r#"[{"name":"a","primaryRoot":"/a","unknownField":1}]"#)
                .is_err()
        );
        assert!(WorkspacesDocument::parse_json(r#"[{"name":"a","cwd":"/a"}]"#).is_err());
    }

    #[test]
    fn preset_metadata_round_trips_name_and_confinement() {
        let meta = workspace_preset_metadata("order-fullstack", true);
        let raw = serde_json::value::to_raw_value(&meta).unwrap();
        assert_eq!(
            parse_workspace_preset_metadata(Some(&raw)),
            (Some("order-fullstack".to_owned()), true)
        );
        let open_meta = workspace_preset_metadata("pi-rs", false);
        let open_raw = serde_json::value::to_raw_value(&open_meta).unwrap();
        assert_eq!(
            parse_workspace_preset_metadata(Some(&open_raw)),
            (Some("pi-rs".to_owned()), false)
        );
        assert_eq!(parse_workspace_preset_metadata(None), (None, false));
    }

    #[test]
    fn workspaces_json_parses_inline_settings_and_rejects_non_object_settings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("workspaces.json");
        std::fs::write(
            &path,
            r#"[
                {
                    "name": "review",
                    "primaryRoot": "/repos/app",
                    "default": true,
                    "settings": {
                        "defaultModel": "claude-haiku-4-5",
                        "defaultTools": ["read", "grep"]
                    }
                },
                {
                    "name": "plain",
                    "primaryRoot": "/repos/app"
                }
            ]"#,
        )
        .unwrap();

        let loaded = load_preset_settings(dir.path(), "default")
            .unwrap()
            .expect("default preset has settings");
        assert_eq!(loaded.path, path);
        assert_eq!(loaded.settings["defaultModel"], "claude-haiku-4-5");
        assert_eq!(
            loaded.settings["defaultTools"],
            serde_json::json!(["read", "grep"])
        );
        let plain = load_preset_settings(dir.path(), "plain")
            .unwrap()
            .expect("preset without inline settings still returns an empty overlay");
        assert_eq!(plain.path, path);
        assert!(plain.settings.is_empty());

        let missing_dir = tempfile::tempdir().unwrap();
        assert!(
            load_preset_settings(missing_dir.path(), "default")
                .unwrap()
                .is_none()
        );

        for bad in [
            r#"[{"name":"a","primaryRoot":"/a","settings":[]}]"#,
            r#"[{"name":"a","primaryRoot":"/a","settings":"fast"}]"#,
            r#"[{"name":"a","primaryRoot":"/a","settings":42}]"#,
        ] {
            assert!(WorkspacesDocument::parse_json(bad).is_err());
        }
    }

    #[test]
    fn workspace_session_directory_name_is_safe_readable_and_collision_free() {
        assert_eq!(
            workspace_session_directory_name("review"),
            "--workspace-review--"
        );
        assert_eq!(
            workspace_session_directory_name("order-fullstack"),
            "--workspace-order-fullstack--"
        );
        assert_eq!(
            workspace_session_directory_name("前端"),
            "--workspace-前端--"
        );
        let spaced = workspace_session_directory_name("Team Space");
        let dashed = workspace_session_directory_name("Team-Space");
        assert!(spaced.starts_with("--workspace-Team-Space-"));
        assert!(spaced.ends_with("--"));
        assert_ne!(spaced, dashed);

        let traversal = workspace_session_directory_name("../escape/dir");
        assert!(traversal.starts_with("--workspace-"));
        assert!(traversal.ends_with("--"));
        assert!(!traversal.contains('/'));
        assert!(!traversal.contains(".."));
    }

    #[test]
    fn workspaces_json_accepts_schema_wrapper_and_exports_json_schema() {
        let wrapped = WorkspacesDocument::parse_json(
            r#"{
                "$schema": "./schemas/workspaces.schema.json",
                "workspaces": [
                    {
                        "name": "review",
                        "primaryRoot": "/repos/app",
                        "default": true,
                        "settings": {
                            "defaultModel": "claude-haiku-4-5"
                        }
                    }
                ]
            }"#,
        )
        .unwrap();
        assert_eq!(
            wrapped.schema.as_deref(),
            Some("./schemas/workspaces.schema.json")
        );
        assert_eq!(wrapped.workspaces().len(), 1);
        assert_eq!(wrapped.resolve("default").unwrap().name, "review");

        let round_trip = serde_json::to_string(&wrapped).unwrap();
        assert_eq!(
            WorkspacesDocument::parse_json(&round_trip).unwrap(),
            wrapped
        );

        assert!(
            WorkspacesDocument::parse_json(
                r#"{"$schema":"./schemas/workspaces.schema.json","workspaces":[],"extra":true}"#
            )
            .is_err()
        );

        let ws_schema = crate::workspaces_json_schema();
        assert_eq!(ws_schema["$id"], crate::WORKSPACES_SCHEMA_FILE_NAME);
        assert_eq!(
            ws_schema["$defs"]["WorkspacePreset"]["required"],
            serde_json::json!(["name", "primaryRoot"])
        );
        assert!(
            ws_schema["$defs"]["WorkspacePreset"]["properties"]
                .get("primaryRoot")
                .is_some()
        );
        assert_eq!(
            ws_schema["$defs"]["WorkspacePreset"]["properties"]["settings"]["$ref"],
            "./settings.schema.json"
        );
        assert!(
            ws_schema["$defs"]["WorkspacePreset"]["properties"]
                .get("instructions")
                .is_some()
        );
        assert!(
            ws_schema["$defs"]["WorkspacePreset"]["properties"]
                .get("instructionsFile")
                .is_some()
        );
        assert!(
            ws_schema["$defs"]["WorkspaceRootEntry"]["oneOf"][1]["properties"]
                .get("description")
                .is_some()
        );
    }

    #[test]
    fn workspaces_json_parses_root_descriptions_and_preset_instructions() {
        let dir = tempfile::tempdir().unwrap();
        let notes_path = dir.path().join("workspace-notes.md");
        std::fs::write(&notes_path, "  Cross-repo architecture notes.  ").unwrap();

        let doc = WorkspacesDocument::parse_json(
            r#"[
                {
                    "name": "fullstack",
                    "primaryRoot": "/repos/web",
                    "description": "Web + IDL",
                    "instructions": "  Run codegen after editing IDL.  ",
                    "instructionsFile": "workspace-notes.md",
                    "roots": [
                        {
                            "name": "idl",
                            "path": "../idl",
                            "description": "  Thrift IDL definitions  "
                        }
                    ]
                }
            ]"#,
        )
        .unwrap();

        let serialized = serde_json::to_value(&doc).unwrap();
        assert_eq!(serialized[0]["primaryRoot"], "/repos/web");
        assert!(serialized[0].get("cwd").is_none());

        let preset = doc.resolve("fullstack").unwrap();
        assert_eq!(
            preset.roots[0].description.as_deref(),
            Some("Thrift IDL definitions")
        );
        assert_eq!(
            preset.instructions.as_deref(),
            Some("Run codegen after editing IDL.")
        );
        assert_eq!(
            preset.instructions_file.as_deref(),
            Some(Path::new("workspace-notes.md"))
        );

        let (resolved, warning) = resolve_preset_instructions(preset, dir.path());
        assert!(warning.is_none());
        let file = resolved.expect("resolved workspace instructions");
        assert_eq!(file.path, notes_path);
        assert_eq!(
            file.content,
            "Cross-repo architecture notes.\n\nRun codegen after editing IDL."
        );

        // Missing instructionsFile returns a warning while retaining inline instructions.
        let mut missing = preset.clone();
        missing.instructions_file = Some(PathBuf::from("missing.md"));
        let (fallback, warning) = resolve_preset_instructions(&missing, dir.path());
        assert!(warning.is_some());
        assert_eq!(fallback.unwrap().content, "Run codegen after editing IDL.");

        // Repeating cwd in roots inherits its custom name and description onto the primary root.
        let primary_dir = dir.path().join("ad_web");
        std::fs::create_dir_all(&primary_dir).unwrap();
        let spec = build_workspace_spec(
            &primary_dir,
            &[WorkspaceRootEntry::new("frontend", &primary_dir)
                .with_description("Primary web app")],
        )
        .unwrap();
        assert_eq!(spec.roots().len(), 1);
        assert_eq!(spec.primary_root().name, "frontend");
        assert_eq!(
            spec.primary_root().description.as_deref(),
            Some("Primary web app")
        );
    }
}
