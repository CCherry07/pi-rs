use std::sync::Arc;

use async_trait::async_trait;
use pi_core::{ToolCallId, ToolExecutionMode, ToolResult, ToolSpec};
use pi_plugin::{Tool, ToolContext, ToolError, ToolUpdateSink};
use serde::Deserialize;
use serde_json::{json, value::RawValue};

use crate::outbox::tools::to_raw_json;
use crate::{DurableOutbox, RunOutboxContext, TaskCheckpoint};

/// Canonical tool identifier for [`CheckpointSaveTool`].
pub const CHECKPOINT_SAVE_TOOL_NAME: &str = "checkpoint_save";
/// Maximum allowed Unicode scalar count for a checkpoint `summary`.
pub const MAX_CHECKPOINT_SUMMARY_CHARS: usize = 1_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
enum CheckpointAction {
    #[default]
    Set,
    Clear,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
enum CheckpointScope {
    #[default]
    Current,
    Global,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CheckpointSaveArgs {
    #[serde(default)]
    action: Option<CheckpointAction>,
    #[serde(default)]
    summary: Option<String>,
    #[serde(default, alias = "waitingFor")]
    waiting_for: Option<String>,
    #[serde(default)]
    scope: Option<CheckpointScope>,
}

enum ParsedCheckpointOp {
    Set {
        scope: CheckpointScope,
        summary: String,
        waiting_for: Option<String>,
    },
    Clear {
        scope: CheckpointScope,
    },
}

impl CheckpointSaveArgs {
    fn parse(raw: &RawValue) -> Result<ParsedCheckpointOp, ToolError> {
        let parsed: Self = serde_json::from_str(raw.get())
            .map_err(|error| ToolError::InvalidArguments(error.to_string()))?;
        let action = parsed.action.unwrap_or(CheckpointAction::Set);
        let scope = parsed.scope.unwrap_or(CheckpointScope::Current);

        match action {
            CheckpointAction::Set => {
                let raw_summary = parsed.summary.ok_or_else(|| {
                    ToolError::InvalidArguments(
                        "checkpoint_save `summary` is required when `action` is `set`".to_owned(),
                    )
                })?;
                let summary = raw_summary.trim();
                if summary.is_empty() {
                    return Err(ToolError::InvalidArguments(
                        "checkpoint_save `summary` must not be empty".to_owned(),
                    ));
                }
                let char_count = summary.chars().count();
                if char_count > MAX_CHECKPOINT_SUMMARY_CHARS {
                    return Err(ToolError::InvalidArguments(format!(
                        "checkpoint_save `summary` exceeds {MAX_CHECKPOINT_SUMMARY_CHARS} Unicode characters (got {char_count})"
                    )));
                }
                let waiting_for = parsed
                    .waiting_for
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty());
                Ok(ParsedCheckpointOp::Set {
                    scope,
                    summary: summary.to_owned(),
                    waiting_for,
                })
            }
            CheckpointAction::Clear => Ok(ParsedCheckpointOp::Clear { scope }),
        }
    }
}

/// Host tool `checkpoint_save` allowing daemon sessions to save, update, or clear
/// structured handoff checkpoints (`summary` + optional `waiting_for`) before sleeping.
#[derive(Clone)]
pub struct CheckpointSaveTool {
    outbox: DurableOutbox,
    default_run_context: Option<RunOutboxContext>,
}

impl CheckpointSaveTool {
    pub fn new(outbox: DurableOutbox) -> Self {
        Self {
            outbox,
            default_run_context: None,
        }
    }

    pub fn with_run_context(mut self, run_context: RunOutboxContext) -> Self {
        self.default_run_context = Some(run_context);
        self
    }
}

pub fn checkpoint_save_tool(outbox: DurableOutbox) -> Arc<dyn Tool> {
    Arc::new(CheckpointSaveTool::new(outbox))
}

#[async_trait]
impl Tool for CheckpointSaveTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            output_schema: None,
            constrained_sampling: None,
            name: CHECKPOINT_SAVE_TOOL_NAME.into(),
            label: "Checkpoint Save".into(),
            description: "Save, update, or clear a concise structured task handoff checkpoint (`summary` and optional `waiting_for`) in SQLite for the next wake."
                .into(),
            parameters: pi_core::json::parse_raw_value(
                &serde_json::to_vec(&json!({
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "action": {
                            "type": "string",
                            "enum": ["set", "clear"],
                            "description": "Whether to save/update ('set', default) or remove ('clear') the checkpoint."
                        },
                        "summary": {
                            "type": "string",
                            "maxLength": MAX_CHECKPOINT_SUMMARY_CHARS,
                            "description": "Concise progress summary and intermediate conclusions (required for 'set', max 1,000 Unicode chars)."
                        },
                        "waiting_for": {
                            "type": "string",
                            "description": "Optional external condition or follow_up check being awaited."
                        },
                        "scope": {
                            "type": "string",
                            "enum": ["current", "global"],
                            "description": "Target scope: active workspace if entered else global ('current', default), or always 'global'."
                        }
                    }
                }))
                .expect("serialize checkpoint_save schema"),
            )
            .expect("parse checkpoint_save schema"),
            execution_mode: ToolExecutionMode::Sequential,
            prompt_snippet: Some(
                "Save or clear a concise task checkpoint before sleeping or scheduling a follow_up check"
                    .into(),
            ),
            prompt_guidelines: Vec::new(),
        }
    }

    fn validate_arguments(&self, input: &Arc<RawValue>) -> Result<(), ToolError> {
        CheckpointSaveArgs::parse(input).map(|_| ())
    }

    async fn execute(
        &self,
        context: ToolContext,
        _tool_call_id: ToolCallId,
        input: Arc<RawValue>,
        _updates: ToolUpdateSink,
    ) -> Result<ToolResult, ToolError> {
        context.signal().check().map_err(|_| ToolError::Aborted)?;
        let op = CheckpointSaveArgs::parse(&input)?;

        let active_run_ctx = context
            .env()
            .get::<RunOutboxContext>()
            .or(self.default_run_context.as_ref());
        let active_workspace = active_run_ctx
            .and_then(RunOutboxContext::workspace)
            .map(str::trim)
            .filter(|s| !s.is_empty());

        match op {
            ParsedCheckpointOp::Set {
                scope,
                summary,
                waiting_for,
            } => {
                let now_ms = active_run_ctx.map_or_else(
                    pi_utils::time::unix_timestamp_ms,
                    RunOutboxContext::now_ms_or_wall_clock,
                );
                let target_workspace = match scope {
                    CheckpointScope::Current => active_workspace,
                    CheckpointScope::Global => None,
                };
                let checkpoint = match target_workspace {
                    Some(ws) => TaskCheckpoint::for_workspace(ws, summary, waiting_for, now_ms),
                    None => TaskCheckpoint::global(summary, waiting_for, now_ms),
                };
                self.outbox
                    .save_task_checkpoint(&checkpoint)
                    .map_err(|err| ToolError::Execution(err.to_string()))?;

                let structured = to_raw_json(&json!({
                    "action": "set",
                    "scopeKey": checkpoint.scope_key,
                    "workspace": checkpoint.workspace,
                    "summary": checkpoint.summary,
                    "waitingFor": checkpoint.waiting_for,
                    "updatedAtMs": checkpoint.updated_at_ms,
                }))?;
                let mut result = ToolResult::text(format!(
                    "Saved task checkpoint for scope `{}`.",
                    checkpoint.scope_key
                ));
                result.structured_content = Some(structured);
                Ok(result)
            }
            ParsedCheckpointOp::Clear { scope } => {
                let scope_key = match scope {
                    CheckpointScope::Current => active_workspace.unwrap_or("global"),
                    CheckpointScope::Global => "global",
                };
                let removed = self
                    .outbox
                    .clear_task_checkpoint(scope_key)
                    .map_err(|err| ToolError::Execution(err.to_string()))?;

                let structured = to_raw_json(&json!({
                    "action": "clear",
                    "scopeKey": scope_key,
                    "removed": removed,
                }))?;
                let mut result = ToolResult::text(if removed {
                    format!("Cleared task checkpoint for scope `{scope_key}`.")
                } else {
                    format!("No task checkpoint found for scope `{scope_key}`.")
                });
                result.structured_content = Some(structured);
                Ok(result)
            }
        }
    }
}
