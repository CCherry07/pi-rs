//! Metadata & wire-field codecs and Coding environment builders.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use pi_core::{Environment, EnvironmentBuilder};
use serde::Deserialize;
use serde_json::{Map, Value, value::RawValue};

use crate::{WorkspaceError, WorkspaceSnapshot, WorkspaceSpec};

/// Durable session metadata key storing the full versioned [`WorkspaceSpec`].
pub const WORKSPACE_METADATA_KEY: &str = "pi-rs.workspace";

/// Top-level Pi v4 session header wire field storing the execution directory.
pub const WORKSPACE_WIRE_CWD_KEY: &str = "cwd";

/// Runtime-only `Environment` metadata key storing the Coding host agent profile directory.
/// Never persisted into durable session headers.
pub const AGENT_DIR_ENV_KEY: &str = "pi-rs.agent-dir";

/// Runtime-only `Environment` metadata key storing the Coding host's resolved project trust.
/// Never persisted into durable session headers.
pub const PROJECT_TRUSTED_ENV_KEY: &str = "pi-rs.project-trusted";

/// Runtime-only Coding host facts carried in [`Environment`] alongside [`WorkspaceSnapshot`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodingHostContext {
    pub agent_dir: PathBuf,
    pub project_trusted: bool,
}

impl CodingHostContext {
    pub fn new(agent_dir: impl Into<PathBuf>, project_trusted: bool) -> Self {
        Self {
            agent_dir: agent_dir.into(),
            project_trusted,
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WorkspaceMetadataHead {
    schema_version: u32,
}

/// Encodes a [`WorkspaceSpec`] as a versioned JSON [`Value`] (`schemaVersion: 1`).
pub fn encode_workspace_metadata_value(spec: &WorkspaceSpec) -> Result<Value, WorkspaceError> {
    let mut value =
        serde_json::to_value(spec).map_err(|error| WorkspaceError(error.to_string()))?;
    value["schemaVersion"] = Value::from(1);
    Ok(value)
}

/// Encodes a [`WorkspaceSpec`] as a versioned raw JSON document (`schemaVersion: 1`).
pub fn encode_workspace_metadata(spec: &WorkspaceSpec) -> Result<Arc<RawValue>, WorkspaceError> {
    let value = encode_workspace_metadata_value(spec)?;
    serde_json::value::to_raw_value(&value)
        .map(Arc::from)
        .map_err(|error| WorkspaceError(error.to_string()))
}

/// Encodes a filesystem directory path for the top-level Pi v4 `"cwd"` wire field.
pub fn encode_wire_cwd(cwd: &Path) -> Result<Arc<RawValue>, WorkspaceError> {
    serde_json::value::to_raw_value(cwd)
        .map(Arc::from)
        .map_err(|error| WorkspaceError(error.to_string()))
}

/// Decodes a single versioned `"pi-rs.workspace"` raw value, optionally validating
/// agreement with an explicit Pi v4 `"cwd"` header wire field.
pub fn decode_workspace_metadata_raw(
    value: &RawValue,
    expected_cwd: Option<&Path>,
) -> Result<WorkspaceSpec, WorkspaceError> {
    let head: WorkspaceMetadataHead = serde_json::from_str(value.get())
        .map_err(|error| WorkspaceError(format!("invalid workspace metadata: {error}")))?;
    if head.schema_version != 1 {
        return Err(WorkspaceError("unsupported workspace schemaVersion".into()));
    }
    let spec: WorkspaceSpec = serde_json::from_str(value.get())
        .map_err(|error| WorkspaceError(format!("invalid workspace metadata: {error}")))?;
    if let Some(expected_cwd) = expected_cwd
        && spec.cwd() != expected_cwd
    {
        return Err(WorkspaceError(
            "workspace executionDir disagrees with session cwd".into(),
        ));
    }
    Ok(spec)
}

/// Decodes the top-level Pi v4 `"cwd"` wire field if present.
pub fn decode_wire_cwd(
    wire_fields: &BTreeMap<String, Arc<RawValue>>,
) -> Result<Option<PathBuf>, WorkspaceError> {
    let Some(raw) = wire_fields.get(WORKSPACE_WIRE_CWD_KEY) else {
        return Ok(None);
    };
    serde_json::from_str::<PathBuf>(raw.get())
        .map(Some)
        .map_err(|error| WorkspaceError(format!("invalid session cwd wire field: {error}")))
}

/// Reads and validates a [`WorkspaceSpec`] from a header metadata JSON object and
/// top-level wire fields (`"cwd"`), falling back to single-root `from_cwd` only
/// when `"pi-rs.workspace"` metadata is absent.
pub fn decode_workspace_from_header_parts(
    metadata: Option<&RawValue>,
    wire_fields: &BTreeMap<String, Arc<RawValue>>,
) -> Result<Option<WorkspaceSpec>, WorkspaceError> {
    let wire_cwd = decode_wire_cwd(wire_fields)?;
    let workspace_raw = match metadata {
        Some(raw) => {
            let map: BTreeMap<String, Box<RawValue>> = serde_json::from_str(raw.get())
                .map_err(|error| WorkspaceError(format!("invalid session metadata: {error}")))?;
            map.get(WORKSPACE_METADATA_KEY)
                .map(|value| Arc::from(value.clone()))
        }
        None => None,
    };
    match (workspace_raw, wire_cwd) {
        (Some(raw), wire_cwd) => decode_workspace_metadata_raw(&raw, wire_cwd.as_deref()).map(Some),
        (None, Some(cwd)) => Ok(Some(WorkspaceSpec::from_cwd(cwd))),
        (None, None) => Ok(None),
    }
}

/// Inserts `"pi-rs.workspace"` into a durable JSON metadata map.
pub fn insert_workspace_metadata(
    map: &mut Map<String, Value>,
    spec: &WorkspaceSpec,
) -> Result<(), WorkspaceError> {
    map.insert(
        WORKSPACE_METADATA_KEY.to_string(),
        encode_workspace_metadata_value(spec)?,
    );
    Ok(())
}

/// Attaches workspace and optional Coding host attributes onto an [`EnvironmentBuilder`].
pub fn attach_coding_environment(
    mut builder: EnvironmentBuilder,
    workspace: impl Into<WorkspaceSnapshot>,
    host: Option<CodingHostContext>,
) -> EnvironmentBuilder {
    let snapshot = workspace.into();
    if let Ok(raw) = encode_workspace_metadata(snapshot.spec()) {
        builder = builder.metadata_raw(WORKSPACE_METADATA_KEY, raw);
    }
    builder = builder.extension(snapshot);
    if let Some(host) = host {
        if let Ok(raw) = serde_json::value::to_raw_value(&host.agent_dir) {
            builder = builder.metadata_raw(AGENT_DIR_ENV_KEY, Arc::from(raw));
        }
        if let Ok(raw) = serde_json::value::to_raw_value(&host.project_trusted) {
            builder = builder.metadata_raw(PROJECT_TRUSTED_ENV_KEY, Arc::from(raw));
        }
        builder = builder.extension(host);
    }
    builder
}

/// Builds a Coding [`Environment`] containing both in-process extensions and
/// cross-boundary JSON metadata (`cdylib` / JS-safe).
pub fn coding_environment(
    workspace: impl Into<WorkspaceSnapshot>,
    host: Option<CodingHostContext>,
) -> Environment {
    attach_coding_environment(Environment::builder(), workspace, host).build()
}

/// Builds a lightweight [`Environment`] carrying only a workspace snapshot + metadata.
pub fn workspace_environment(workspace: impl Into<WorkspaceSnapshot>) -> Environment {
    coding_environment(workspace, None)
}
