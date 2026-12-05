use pi_plugin::{AgentPluginContext, PluginError, ToolCallBlock, ToolCallEvent, ToolCallPatch};
use pi_workspace::{CodingContextExt, WorkspaceSnapshot};

use crate::config::WorkspaceConfig;
use crate::tools::{PathArgRequirement, WorkspacePathGuard};

pub(crate) fn check_tool_call_confinement(
    config: &WorkspaceConfig,
    context: &AgentPluginContext,
    event: &ToolCallEvent,
) -> Result<ToolCallPatch, PluginError> {
    if !config.confine_to_roots {
        return Ok(ToolCallPatch::default());
    }
    let path_mode = match event.tool_call.name.as_str() {
        "read" | "write" | "edit" | "hashline_edit" => PathArgRequirement::Required,
        "grep" | "find" | "ls" => PathArgRequirement::OptionalDefaultCwd,
        _ => return Ok(ToolCallPatch::default()),
    };

    let explicit_spec = config
        .resolve_explicit_spec()
        .map_err(|error| PluginError::Failure(error.to_string()))?;
    let snapshot = match explicit_spec {
        Some(spec) => WorkspaceSnapshot::from(spec),
        None => context
            .require_workspace()
            .map_err(|error| PluginError::Failure(error.to_string()))?,
    };
    let guard = WorkspacePathGuard::new(snapshot, true);

    let parsed: serde_json::Value =
        serde_json::from_str(event.validated_args.get()).unwrap_or(serde_json::Value::Null);
    let requested = match path_mode {
        PathArgRequirement::Required => parsed.get("path").and_then(serde_json::Value::as_str),
        PathArgRequirement::OptionalDefaultCwd => Some(
            parsed
                .get("path")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("."),
        ),
        PathArgRequirement::None => None,
    };

    if let Some(requested) = requested
        && let Err(error) = guard.check_path(requested)
    {
        return Ok(ToolCallPatch {
            arguments: None,
            block: Some(ToolCallBlock {
                reason: error.to_string(),
                terminate: false,
            }),
        });
    }

    Ok(ToolCallPatch::default())
}
