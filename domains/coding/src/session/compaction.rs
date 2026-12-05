//! Pi Coding summary prompts and file-operation metadata.

use std::collections::HashSet;
use std::sync::Arc;

use pi::session::{
    AgentMessage, CompactionPreparation, FileOperations, SessionCompactionPolicy, SessionEntry,
    SharedSessionRecord,
};
use pi_core::Message;
use serde_json::{Value, json, value::RawValue};

const SUMMARIZATION_PROMPT: &str = r#"The messages above are a conversation to summarize. Create a structured context checkpoint summary that another LLM will use to continue the work.

Use this EXACT format:

## Goal
[What is the user trying to accomplish? Can be multiple items if the session covers different tasks.]

## Constraints & Preferences
- [Any constraints, preferences, or requirements mentioned by user]
- [Or "(none)" if none were mentioned]

## Progress
### Done
- [x] [Completed tasks/changes]

### In Progress
- [ ] [Current work]

### Blocked
- [Issues preventing progress, if any]

## Key Decisions
- **[Decision]**: [Brief rationale]

## Next Steps
1. [Ordered list of what should happen next]

## Critical Context
- [Any data, examples, or references needed to continue]
- [Or "(none)" if not applicable]

Keep each section concise. Preserve exact file paths, function names, and error messages."#;

const UPDATE_SUMMARIZATION_PROMPT: &str = r#"The messages above are NEW conversation messages to incorporate into the existing summary provided in <previous-summary> tags.

Update the existing structured summary with new information. RULES:
- PRESERVE all existing information from the previous summary
- ADD new progress, decisions, and context from the new messages
- UPDATE the Progress section: move items from "In Progress" to "Done" when completed
- UPDATE "Next Steps" based on what was accomplished
- PRESERVE exact file paths, function names, and error messages
- If something is no longer relevant, you may remove it

Use this EXACT format:

## Goal
[Preserve existing goals, add new ones if the task expanded]

## Constraints & Preferences
- [Preserve existing, add new ones discovered]

## Progress
### Done
- [x] [Include previously done items AND newly completed items]

### In Progress
- [ ] [Current work - update based on progress]

### Blocked
- [Current blockers - remove if resolved]

## Key Decisions
- **[Decision]**: [Brief rationale] (preserve all previous, add new)

## Next Steps
1. [Update based on current state]

## Critical Context
- [Preserve important context, add new if needed]

Keep each section concise. Preserve exact file paths, function names, and error messages."#;

const TURN_PREFIX_SUMMARIZATION_PROMPT: &str = r#"The messages above are earlier context from an ongoing conversation. Later messages are stored separately and do not need to be reconstructed.

Create a concise checkpoint of the user's request and the progress shown above. This checkpoint will be placed before the later messages so the conversation can continue with the necessary context.

## Original Request
[What did the user ask for?]

## Progress So Far
- [Key decisions and work completed in these messages]

## Context Needed to Continue
- [Information from these messages needed to understand the later work]

Only summarize information explicitly present above. Do not infer or recreate later messages."#;

const BRANCH_SUMMARIZATION_PROMPT: &str = "Create a structured summary of this conversation branch for context when returning later.\n\nUse this EXACT format:\n\n## Goal\n[What was the user trying to accomplish in this branch?]\n\n## Constraints & Preferences\n- [Any constraints, preferences, or requirements mentioned]\n- [Or \"(none)\" if none were mentioned]\n\n## Progress\n### Done\n- [x] [Completed tasks/changes]\n\n### In Progress\n- [ ] [Work that was started but not finished]\n\n### Blocked\n- [Issues preventing progress, if any]\n\n## Key Decisions\n- **[Decision]**: [Brief rationale]\n\n## Next Steps\n1. [What should happen next to continue this work]\n\nKeep each section concise. Preserve exact file paths, function names, and error messages.";

/// Coding policy matching Pi's read/write/edit tracking and summary format.
#[derive(Debug, Default)]
pub struct CodingCompactionPolicy;

impl SessionCompactionPolicy for CodingCompactionPolicy {
    fn summary_prompt(&self, updating: bool) -> &str {
        if updating {
            UPDATE_SUMMARIZATION_PROMPT
        } else {
            SUMMARIZATION_PROMPT
        }
    }

    fn turn_prefix_prompt(&self) -> &str {
        TURN_PREFIX_SUMMARIZATION_PROMPT
    }

    fn branch_prompt(&self) -> &str {
        BRANCH_SUMMARIZATION_PROMPT
    }

    fn prepare(
        &self,
        path_entries: &[SharedSessionRecord],
        preparation: &mut CompactionPreparation,
    ) {
        let mut file_ops = FileOperations::default();
        if let Some(previous) =
            path_entries
                .iter()
                .rev()
                .find_map(|record| match record.entry.as_ref() {
                    SessionEntry::Compaction(previous) => Some(previous),
                    _ => None,
                })
            && previous.from_hook != Some(true)
            && let Some(details) = &previous.details
            && let Ok(details) = serde_json::from_str::<Value>(details.get())
        {
            extend_string_set(&mut file_ops.read, details.get("readFiles"));
            extend_string_set(&mut file_ops.edited, details.get("modifiedFiles"));
        }
        for message in preparation
            .messages_to_summarize
            .iter()
            .chain(&preparation.turn_prefix_messages)
        {
            extract_file_operations(message, &mut file_ops);
        }
        preparation.file_ops = file_ops;
    }

    fn prepare_branch(
        &self,
        path_entries: &[SharedSessionRecord],
        preparation: &mut CompactionPreparation,
    ) {
        let mut file_ops = FileOperations::default();
        for entry in path_entries {
            if let SessionEntry::BranchSummary(summary) = entry.entry.as_ref()
                && summary.from_hook != Some(true)
                && let Some(details) = &summary.details
                && let Ok(details) = serde_json::from_str::<Value>(details.get())
            {
                extend_string_set(&mut file_ops.read, details.get("readFiles"));
                extend_string_set(&mut file_ops.edited, details.get("modifiedFiles"));
            }
        }
        for message in &preparation.messages_to_summarize {
            extract_file_operations(message, &mut file_ops);
        }
        preparation.file_ops = file_ops;
    }

    fn finalize(
        &self,
        preparation: &CompactionPreparation,
        summary: &mut String,
    ) -> Option<Arc<RawValue>> {
        let (read_files, modified_files) = compute_file_lists(&preparation.file_ops);
        summary.push_str(&format_file_operations(&read_files, &modified_files));
        serde_json::value::to_raw_value(
            &json!({ "readFiles": read_files, "modifiedFiles": modified_files }),
        )
        .ok()
        .map(Arc::from)
    }
}

fn extract_file_operations(message: &AgentMessage, file_ops: &mut FileOperations) {
    if message.role() == "toolResult" {
        // AgentMessage preserves unknown wire extensions, including the calls
        // executed within a codemode script's result.
        if let Ok(value) = serde_json::to_value(message)
            && let Some(calls) = value
                .pointer("/nestedCalls/calls")
                .and_then(Value::as_array)
        {
            for call in calls {
                if let (Some(name), Some(arguments)) = (
                    call.get("name").and_then(Value::as_str),
                    call.get("arguments"),
                ) {
                    add_file_operation(name, arguments, file_ops);
                }
            }
        }
    } else if let Some(Message::Assistant(message)) = message.as_standard() {
        for call in message.tool_calls() {
            if let Ok(arguments) = serde_json::from_str::<Value>(call.arguments.get()) {
                add_file_operation(&call.name, &arguments, file_ops);
            }
        }
    }
}

fn add_file_operation(name: &str, arguments: &Value, file_ops: &mut FileOperations) {
    let Some(path) = arguments
        .get("path")
        .and_then(Value::as_str)
        .filter(|path| !path.is_empty())
    else {
        return;
    };
    match name {
        "read" => {
            file_ops.read.insert(path.to_string());
        }
        "write" => {
            file_ops.written.insert(path.to_string());
        }
        "edit" => {
            file_ops.edited.insert(path.to_string());
        }
        _ => {}
    }
}

fn extend_string_set(target: &mut HashSet<String>, value: Option<&Value>) {
    if let Some(Value::Array(values)) = value {
        target.extend(values.iter().filter_map(Value::as_str).map(str::to_string));
    }
}

pub(super) fn compute_file_lists(file_ops: &FileOperations) -> (Vec<String>, Vec<String>) {
    let modified = file_ops
        .written
        .union(&file_ops.edited)
        .cloned()
        .collect::<HashSet<_>>();
    let mut read_files = file_ops
        .read
        .difference(&modified)
        .cloned()
        .collect::<Vec<_>>();
    let mut modified_files = modified.into_iter().collect::<Vec<_>>();
    // JavaScript Array.sort compares UTF-16 code units, not Unicode scalars.
    read_files.sort_by(|left, right| left.encode_utf16().cmp(right.encode_utf16()));
    modified_files.sort_by(|left, right| left.encode_utf16().cmp(right.encode_utf16()));
    (read_files, modified_files)
}

fn format_file_operations(read_files: &[String], modified_files: &[String]) -> String {
    let mut sections = Vec::new();
    if !read_files.is_empty() {
        sections.push(format!(
            "<read-files>\n{}\n</read-files>",
            read_files.join("\n")
        ));
    }
    if !modified_files.is_empty() {
        sections.push(format!(
            "<modified-files>\n{}\n</modified-files>",
            modified_files.join("\n")
        ));
    }
    if sections.is_empty() {
        String::new()
    } else {
        format!("\n\n{}", sections.join("\n\n"))
    }
}

#[cfg(test)]
#[path = "compaction_tests.rs"]
mod tests;
