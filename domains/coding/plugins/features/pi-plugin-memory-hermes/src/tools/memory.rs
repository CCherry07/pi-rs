//! `memory` tool adapter over `CoreMemoryStore` + `SearchIndex` mirror sync.

use std::sync::Arc;

use async_trait::async_trait;
use pi_core::{ToolCallId, ToolExecutionMode, ToolResult, ToolSpec};
use pi_plugin::{Tool, ToolContext, ToolError, ToolUpdateSink};
use serde_json::{Value, json, value::RawValue};

use super::{optional_string, required, store_error, tool_json};
use crate::config::{MEMORY_TOOL_DESCRIPTION, char_len};
use crate::core_memory::{
    CoreMemoryStore, MemoryMutationOperation, MemoryResult, MutationAction, PendingMemoryRequest,
    should_stage,
};
use crate::index::SearchIndex;
use crate::model::MemoryTarget;
use crate::review::execution::{HermesRunKind, HermesRunState, HermesRuns};
use crate::{parse_json, raw_json, sync_markdown_memories};

pub(super) struct MemoryTool {
    core_memory: Arc<CoreMemoryStore>,
    index: Arc<SearchIndex>,
    runs: Arc<HermesRuns>,
}

impl MemoryTool {
    pub(super) fn new(
        core_memory: Arc<CoreMemoryStore>,
        index: Arc<SearchIndex>,
        runs: Arc<HermesRuns>,
    ) -> Self {
        Self {
            core_memory,
            index,
            runs,
        }
    }

    fn execute_memory(
        &self,
        run: Option<&HermesRunState>,
        input: &Value,
    ) -> Result<ToolResult, ToolError> {
        let mut input = input.clone();
        if input.get("content").is_none()
            && let Some(content) = input.get("new_text").cloned()
        {
            input["content"] = content;
        }
        let target = target(&input)?;
        if !matches!(target, MemoryTarget::Memory | MemoryTarget::User) {
            return Ok(ToolResult::error("memory target must be memory or user"));
        }
        let request = if let Some(operations) = input
            .get("operations")
            .and_then(Value::as_array)
            .filter(|operations| !operations.is_empty())
        {
            let mut plan = Vec::new();
            for op in operations {
                let action = match op.get("action").and_then(Value::as_str) {
                    Some("add") => MutationAction::Add,
                    Some("replace") => MutationAction::Replace,
                    Some("remove") => MutationAction::Remove,
                    _ => {
                        return self.finish_memory(
                            run,
                            target,
                            MemoryResult::consolidation_error(
                                "Unknown or missing memory action. No operations were applied (batch is all-or-nothing).",
                            ),
                        );
                    }
                };
                plan.push(MemoryMutationOperation {
                    action,
                    content: optional_string(op, "content")
                        .or_else(|| optional_string(op, "new_text")),
                    old_text: optional_string(op, "old_text"),
                    category: None,
                    failure_reason: None,
                    project: None,
                });
            }
            PendingMemoryRequest::Batch { operations: plan }
        } else {
            match required(&input, "action")? {
                "add" => PendingMemoryRequest::Add {
                    content: required(&input, "content")?.to_string(),
                },
                "replace" => PendingMemoryRequest::Replace {
                    old_text: required(&input, "old_text")?.to_string(),
                    content: required(&input, "content")?.to_string(),
                },
                "remove" => PendingMemoryRequest::Remove {
                    old_text: required(&input, "old_text")?.to_string(),
                },
                _ => return Ok(ToolResult::error("Unknown memory action")),
            }
        };

        let run_kind = run
            .map(|state| state.kind)
            .unwrap_or(HermesRunKind::Foreground);
        let mut result = if let Some(reason) =
            should_stage(run_kind, &request, self.core_memory.config())
        {
            let (mut validation, would_change) = self
                .core_memory
                .validate_request(target, &request)
                .map_err(store_error)?;
            if !validation.success {
                if let PendingMemoryRequest::Replace { old_text, .. }
                | PendingMemoryRequest::Remove { old_text } = &request
                {
                    add_wrong_target_hint(&self.core_memory, target, old_text, &mut validation);
                }
                return self.finish_memory(run, target, validation);
            }
            if !would_change {
                return self.finish_memory(run, target, validation);
            }
            let base_fingerprint = self
                .core_memory
                .target_fingerprint(target)
                .map_err(store_error)?;
            let origin = match run_kind {
                HermesRunKind::Foreground => "foreground",
                HermesRunKind::Review => "background_review",
                HermesRunKind::Curator { .. } => "curator",
            };
            let entry = self
                .core_memory
                .approval()
                .stage(target, request, origin, reason, base_fingerprint)
                .map_err(store_error)?;
            MemoryResult {
                success: true,
                done: Some(true),
                staged: Some(true),
                pending_id: Some(entry.id.clone()),
                target: Some(target),
                message: Some(format!(
                    "Memory change staged for approval ({reason}; id: {}). Run `/memory pending` or `/memory approve {}` to commit.",
                    entry.id, entry.id
                )),
                ..MemoryResult::default()
            }
        } else {
            let mut applied = self
                .core_memory
                .apply_pending_request(target, &request)
                .map_err(store_error)?;
            if !applied.success
                && let PendingMemoryRequest::Replace { old_text, .. }
                | PendingMemoryRequest::Remove { old_text } = &request
            {
                add_wrong_target_hint(&self.core_memory, target, old_text, &mut applied);
            }
            applied
        };
        if result.success
            && result.staged != Some(true)
            && let Err(error) = sync_markdown_memories(&self.core_memory, &self.index)
        {
            let warning = format!("Saved to Markdown, but SQLite search sync failed: {error}");
            result.warning = Some(warning.clone());
            result.warnings.push(warning.clone());
            result.message = Some(match result.message.take() {
                Some(message) => format!("{message} Warning: {warning}"),
                None => warning,
            });
        }
        self.finish_memory(run, target, result)
    }

    fn finish_memory(
        &self,
        run: Option<&HermesRunState>,
        target: MemoryTarget,
        result: MemoryResult,
    ) -> Result<ToolResult, ToolError> {
        let result = match run {
            Some(run) => run.consolidation.observe(result),
            None => result,
        };
        let retryable = result.consolidation_failure && result.done != Some(true);
        let result = render_memory_result(result);
        let mut details = result
            .details
            .as_deref()
            .map(parse_json)
            .transpose()
            .map_err(|error| ToolError::Execution(error.to_string()))?
            .unwrap_or_else(|| json!({}));
        if result.is_error {
            if retryable {
                let current_entries = self.core_memory.entries(target).map_err(store_error)?;
                let current = char_len(&current_entries.join("\n§\n"));
                if details.get("current_entries").is_none() {
                    details["current_entries"] = json!(&current_entries);
                }
                if details.get("usage").is_none() {
                    let limit = match target {
                        MemoryTarget::Memory => self.core_memory.config().memory_char_limit,
                        MemoryTarget::User => self.core_memory.config().user_char_limit,
                        MemoryTarget::Project | MemoryTarget::Failure => unreachable!(
                            "the public memory tool accepts only memory and user targets"
                        ),
                    };
                    details["usage"] = json!(format!("{current}/{limit} chars"));
                }
                details["guidance"] = json!(
                    "Use replace/remove or an atomic operations batch to consolidate, then retry within this turn. Do not start another Agent."
                );
            }
        } else {
            details["done"] = json!(true);
            if details.get("staged").and_then(Value::as_bool) == Some(true) {
                let pending_id = details
                    .get("pending_id")
                    .and_then(Value::as_str)
                    .unwrap_or("pending");
                details["_change"] =
                    json!(format!("Memory staged: {} ({pending_id})", target.as_str()));
            } else if details.get("message").and_then(Value::as_str)
                != Some("Entry already exists (no duplicate added).")
            {
                details["_change"] = json!(format!("Memory updated: {}", target.as_str()));
            }
            if let Some(object) = details.as_object_mut() {
                object.remove("entries");
            }
        }
        Ok(tool_json(details.to_string(), details, result.is_error))
    }
}

#[async_trait]
impl Tool for MemoryTool {
    fn spec(&self) -> ToolSpec {
        let parameters = json!({
            "type": "object",
            "properties": {
                "action": { "type": "string", "enum": ["add", "replace", "remove"] },
                "target": { "type": "string", "enum": ["memory", "user"] },
                "content": { "type": "string" },
                "old_text": { "type": "string" },
                "new_text": { "type": "string" },
                "operations": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "action": { "type": "string", "enum": ["add", "replace", "remove"] },
                            "content": { "type": "string" },
                            "new_text": { "type": "string" },
                            "old_text": { "type": "string" }
                        },
                        "required": ["action"]
                    }
                }
            }
        });
        ToolSpec {
            output_schema: None,
            constrained_sampling: None,
            name: "memory".to_string(),
            label: "Memory".to_string(),
            description: MEMORY_TOOL_DESCRIPTION.to_string(),
            parameters: raw_json(&parameters),
            execution_mode: ToolExecutionMode::Sequential,
            prompt_snippet: Some("Save durable user facts and notes.".to_string()),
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
        let input: Value =
            parse_json(&input).map_err(|error| ToolError::InvalidArguments(error.to_string()))?;
        let run = self.runs.get(context.run_id());
        if context.run_id().is_some() && run.is_none() {
            return Err(ToolError::Execution(
                "Hermes invocation state is unavailable. Start this execution with the matching Hermes plugin; recreate a review after reloading its generation.".into(),
            ));
        }
        let _cwd = pi_tool_support::require_tool_cwd(&context)?;
        let result = self.execute_memory(run.as_deref(), &input)?;
        context.signal().check().map_err(|_| ToolError::Aborted)?;
        Ok(result)
    }
}

fn target(input: &Value) -> Result<MemoryTarget, ToolError> {
    MemoryTarget::parse(
        input
            .get("target")
            .and_then(Value::as_str)
            .unwrap_or("memory"),
    )
    .map_err(store_error)
}

fn add_wrong_target_hint(
    store: &CoreMemoryStore,
    target: MemoryTarget,
    old_text: &str,
    result: &mut MemoryResult,
) {
    if result.success
        || !result
            .error
            .as_deref()
            .is_some_and(|error| error.starts_with("No entry matched"))
    {
        return;
    }
    let alternatives = store
        .matching_targets(old_text)
        .into_iter()
        .filter(|candidate| *candidate != target)
        .collect::<Vec<_>>();
    if alternatives.is_empty() {
        return;
    }
    let targets = alternatives
        .iter()
        .map(|target| format!("\"{}\"", target.as_str()))
        .collect::<Vec<_>>()
        .join(", ");
    result.error = Some(format!(
        "No match in target \"{}\"; matching entry found in {} {targets}. Retry with the displayed target.",
        target.as_str(),
        if alternatives.len() == 1 {
            "target"
        } else {
            "targets"
        }
    ));
    result.matching_targets = alternatives;
}

fn render_memory_result(result: MemoryResult) -> ToolResult {
    let is_error = !result.success;
    let text = if result.success && !result.evicted_entries.is_empty() {
        let mut lines = vec![
            result.message.clone().unwrap_or_default(),
            String::new(),
            "Rotated active memory entries:".to_string(),
            String::new(),
        ];
        for (index, entry) in result.evicted_entries.iter().enumerate() {
            lines.push(format!("{}. {entry}", index + 1));
            lines.push(String::new());
        }
        lines.push("If one of these entries should stay active, add it again.".to_string());
        if let Some(usage) = result.usage.as_deref() {
            lines.push(format!("Usage: {usage}"));
        }
        lines.join("\n").trim().to_string()
    } else {
        serde_json::to_string(&result).unwrap_or_else(|error| error.to_string())
    };
    let details = serde_json::to_value(result)
        .ok()
        .map(|details| raw_json(&details));
    ToolResult {
        structured_content: None,
        content: vec![pi_core::ContentBlock::Text(pi_core::TextContent::new(text))],
        details,
        usage: None,
        added_tool_names: None,
        is_error,
        terminate: false,
    }
}
