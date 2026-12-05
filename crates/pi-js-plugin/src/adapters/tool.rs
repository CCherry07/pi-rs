//! Tool adapter and result patch decoders for JavaScript extensions.

use std::sync::Arc;

use async_trait::async_trait;
use pi_core::{ContentBlock, ToolCallId, ToolResult, ToolSpec, Usage};
use pi_plugin::{Tool, ToolContext, ToolError, ToolResultPatch, ToolUpdateSink};
use serde::Deserialize;
use serde_json::value::RawValue;
use serde_json::{Value, json};

use crate::generation::{JsGenerationLease, JsInvokeError};
use crate::manifest::{JsInvocationKind, JsToolManifest};
use crate::raw_from_value;

pub(crate) struct JsTool {
    pub(super) namespace: Option<pi_plugin::ToolNamespace>,
    callback_id: String,
    prepare_callback_id: Option<String>,
    spec: ToolSpec,
    lease: Arc<JsGenerationLease>,
}

impl JsTool {
    pub(crate) fn new(manifest: JsToolManifest, lease: Arc<JsGenerationLease>) -> Self {
        Self {
            namespace: manifest.namespace,
            callback_id: manifest.callback_id,
            prepare_callback_id: manifest.prepare_callback_id,
            spec: ToolSpec {
                output_schema: None,
                constrained_sampling: None,
                name: manifest.name,
                label: manifest.label,
                description: manifest.description,
                parameters: raw_from_value(&manifest.parameters)
                    .expect("JavaScript tool parameters are valid JSON"),
                execution_mode: manifest.execution_mode,
                prompt_snippet: manifest.prompt_snippet,
                prompt_guidelines: manifest.prompt_guidelines,
            },
            lease,
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct JsToolResult {
    content: Vec<ContentBlock>,
    #[serde(default, deserialize_with = "present_structured_content")]
    pub(crate) structured_content: Option<Value>,
    #[serde(default)]
    details: Option<Value>,
    #[serde(default)]
    usage: Option<Usage>,
    #[serde(default)]
    added_tool_names: Option<Vec<String>>,
    #[serde(default)]
    is_error: bool,
    #[serde(default)]
    terminate: bool,
}

#[derive(Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct JsToolResultPatch {
    #[serde(default)]
    content: Option<Vec<ContentBlock>>,
    #[serde(default, deserialize_with = "present_structured_content")]
    pub(crate) structured_content: Option<Value>,
    #[serde(default)]
    details: Option<Value>,
    #[serde(default)]
    usage: Option<Usage>,
    #[serde(default)]
    added_tool_names: Option<Vec<String>>,
    #[serde(default)]
    is_error: Option<bool>,
    #[serde(default)]
    terminate: Option<bool>,
}

fn present_structured_content<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Value>, D::Error> {
    Value::deserialize(deserializer).map(Some)
}

impl JsToolResultPatch {
    pub(crate) fn into_core(self) -> ToolResultPatch {
        ToolResultPatch {
            content: self.content,
            structured_content: self
                .structured_content
                .as_ref()
                .map(raw_from_value)
                .transpose()
                .expect("JavaScript tool-result patches contain valid JSON"),
            details: self
                .details
                .as_ref()
                .map(raw_from_value)
                .transpose()
                .expect("JavaScript tool-result patches contain valid JSON"),
            usage: self.usage,
            added_tool_names: self.added_tool_names,
            is_error: self.is_error,
            terminate: self.terminate,
        }
    }

    pub(crate) fn merge(&mut self, next: &Self) {
        if next.content.is_some() {
            self.content.clone_from(&next.content);
            self.structured_content.clone_from(&next.structured_content);
        } else if next.structured_content.is_some() {
            self.structured_content.clone_from(&next.structured_content);
        }
        if next.details.is_some() {
            self.details.clone_from(&next.details);
        }
        if next.usage.is_some() {
            self.usage.clone_from(&next.usage);
        }
        if next.added_tool_names.is_some() {
            self.added_tool_names.clone_from(&next.added_tool_names);
        }
        if next.is_error.is_some() {
            self.is_error = next.is_error;
        }
        if next.terminate.is_some() {
            self.terminate = next.terminate;
        }
    }
}

impl TryFrom<JsToolResult> for ToolResult {
    type Error = String;

    fn try_from(result: JsToolResult) -> Result<Self, Self::Error> {
        Ok(Self {
            content: result.content,
            structured_content: result
                .structured_content
                .as_ref()
                .map(raw_from_value)
                .transpose()?,
            details: result.details.as_ref().map(raw_from_value).transpose()?,
            usage: result.usage,
            added_tool_names: result.added_tool_names,
            is_error: result.is_error,
            terminate: result.terminate,
        })
    }
}

#[async_trait]
impl Tool for JsTool {
    fn spec(&self) -> ToolSpec {
        self.spec.clone()
    }

    async fn prepare_arguments(
        &self,
        context: &ToolContext,
        input: Arc<RawValue>,
    ) -> Result<Arc<RawValue>, ToolError> {
        let Some(callback_id) = &self.prepare_callback_id else {
            return Ok(input);
        };
        let result = self
            .lease
            .invoke(
                callback_id,
                JsInvocationKind::ToolPrepareArguments,
                json!({ "input": input, "context": { "cwd": crate::projection::env_cwd_string(context.env()), "workspace": crate::projection::env_workspace_value(context.env()) } }),
                context.plugin_context_handle(),
                None,
            )
            .await
            .map_err(|error| match error {
                JsInvokeError::Aborted => ToolError::Aborted,
                JsInvokeError::Callback(error) => ToolError::InvalidArguments(error.to_string()),
            })?;
        raw_from_value(&result).map_err(ToolError::InvalidArguments)
    }

    async fn execute(
        &self,
        context: ToolContext,
        tool_call_id: ToolCallId,
        input: Arc<RawValue>,
        updates: ToolUpdateSink,
    ) -> Result<ToolResult, ToolError> {
        let response = self
            .lease
            .invoke_tool(
                &self.callback_id,
                json!({
                "context": {
                    "cwd": crate::projection::env_cwd_string(context.env()),
                    "workspace": crate::projection::env_workspace_value(context.env()),
                    "toolCallId": tool_call_id.as_str(),
                },
                "input": input,
                }),
                context.plugin_context_handle(),
                context.signal(),
                updates,
            )
            .await
            .map_err(|error| match error {
                JsInvokeError::Aborted => ToolError::Aborted,
                JsInvokeError::Callback(error) => ToolError::Execution(error.to_string()),
            })?;

        let result = serde_json::from_value::<JsToolResult>(response).map_err(|error| {
            ToolError::Execution(format!("invalid JavaScript tool result: {error}"))
        })?;
        ToolResult::try_from(result).map_err(|error| {
            ToolError::Execution(format!("invalid JavaScript tool result: {error}"))
        })
    }
}
