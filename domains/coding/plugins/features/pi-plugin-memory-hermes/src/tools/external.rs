//! Dynamic tool adapter exposing tools declared by an optional
//! [`crate::providers::ExternalMemoryProvider`] through `MemoryCoordinator`.

use std::sync::Arc;

use async_trait::async_trait;
use pi_core::{ToolCallId, ToolExecutionMode, ToolResult, ToolSpec};
use pi_plugin::{RegisterContext, Tool, ToolContext, ToolError, ToolUpdateSink};
use serde_json::{Value, json, value::RawValue};

use super::tool_json;
use crate::providers::{ExternalToolSpec, MemoryCoordinator};
use crate::{parse_json, raw_json};

pub(super) fn register(
    context: &mut RegisterContext<'_>,
    coordinator: Arc<MemoryCoordinator>,
) -> pi_plugin::Result<()> {
    for spec in coordinator.tool_specs() {
        context.register_tool(Arc::new(ExternalMemoryTool {
            spec,
            coordinator: Arc::clone(&coordinator),
        }))?;
    }
    Ok(())
}

struct ExternalMemoryTool {
    spec: ExternalToolSpec,
    coordinator: Arc<MemoryCoordinator>,
}

#[async_trait]
impl Tool for ExternalMemoryTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            output_schema: None,
            constrained_sampling: None,
            name: self.spec.name.clone(),
            label: self
                .spec
                .label
                .clone()
                .unwrap_or_else(|| self.spec.name.clone()),
            description: self.spec.description.clone(),
            parameters: raw_json(&self.spec.parameters),
            execution_mode: ToolExecutionMode::Sequential,
            prompt_snippet: Some(self.spec.description.clone()),
            prompt_guidelines: Vec::new(),
        }
    }

    async fn execute(
        &self,
        context: ToolContext,
        _tool_call_id: ToolCallId,
        input: Arc<RawValue>,
        _updates: ToolUpdateSink,
    ) -> Result<ToolResult, ToolError> {
        context.signal().check().map_err(|_| ToolError::Aborted)?;
        let args: Value =
            parse_json(&input).map_err(|error| ToolError::InvalidArguments(error.to_string()))?;
        let signal = context.signal().clone();
        let outcome = tokio::select! {
            result = self.coordinator.call_tool(&self.spec.name, args) => result,
            () = signal.wait() => return Err(ToolError::Aborted),
        };
        match outcome {
            Ok(value) => {
                let text = match &value {
                    Value::String(text) => text.clone(),
                    other => {
                        serde_json::to_string_pretty(other).unwrap_or_else(|_| other.to_string())
                    }
                };
                Ok(tool_json(
                    text,
                    json!({
                        "success": true,
                        "tool": self.spec.name,
                        "result": value,
                    }),
                    false,
                ))
            }
            Err(error) => Ok(tool_json(
                error.to_string(),
                json!({
                    "success": false,
                    "tool": self.spec.name,
                    "error": error.to_string(),
                }),
                true,
            )),
        }
    }
}
