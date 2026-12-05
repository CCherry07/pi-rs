//! Slash-command adapter for JavaScript extensions.

use std::sync::Arc;

use async_trait::async_trait;
use pi_plugin::{Command, CommandContext, CommandError, CommandOutcome, CommandSpec};
use serde::Deserialize;
use serde_json::json;

use crate::generation::{JsGenerationLease, JsInvokeError};
use crate::manifest::{JsCommandManifest, JsInvocationKind};

pub(crate) struct JsCommand {
    callback_id: String,
    spec: CommandSpec,
    source_info: Option<pi_plugin::CommandSourceInfo>,
    lease: Arc<JsGenerationLease>,
}

impl JsCommand {
    pub(crate) fn new(manifest: JsCommandManifest, lease: Arc<JsGenerationLease>) -> Self {
        Self {
            callback_id: manifest.callback_id,
            source_info: manifest.source_info,
            spec: CommandSpec {
                name: manifest.invocation_name,
                description: manifest.description,
                argument_hint: manifest.argument_hint,
            },
            lease,
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "camelCase")]
enum JsCommandOutcome {
    Handled,
    Transform { text: String },
}

#[async_trait]
impl Command for JsCommand {
    fn spec(&self) -> CommandSpec {
        self.spec.clone()
    }

    fn metadata(&self) -> Option<pi_plugin::CommandMetadata> {
        self.source_info
            .clone()
            .map(|source_info| pi_plugin::CommandMetadata {
                source: pi_plugin::CommandSource::Extension,
                source_info,
            })
    }

    async fn execute(
        &self,
        context: CommandContext,
        arguments: String,
    ) -> Result<CommandOutcome, CommandError> {
        let result = self
            .lease
            .invoke(
                &self.callback_id,
                JsInvocationKind::Command,
                json!({
                    "context": { "cwd": crate::projection::env_cwd_string(context.env()), "workspace": crate::projection::env_workspace_value(context.env()) },
                    "arguments": arguments,
                }),
                context.plugin_context_handle(),
                Some(context.signal()),
            )
            .await
            .map_err(|error| match error {
                JsInvokeError::Aborted => CommandError::Aborted,
                JsInvokeError::Callback(error) => CommandError::Execution(error.to_string()),
            })?;
        match serde_json::from_value::<JsCommandOutcome>(result)
            .map_err(|error| CommandError::Execution(format!("invalid command result: {error}")))?
        {
            JsCommandOutcome::Handled => Ok(CommandOutcome::Handled),
            JsCommandOutcome::Transform { text } => Ok(CommandOutcome::TransformInput(text)),
        }
    }
}
