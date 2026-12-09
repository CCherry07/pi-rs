//! `memory_search` tool adapter over `SearchIndex`.

use std::sync::Arc;

use async_trait::async_trait;
use pi_core::{ToolCallId, ToolExecutionMode, ToolResult, ToolSpec};
use pi_plugin::{Tool, ToolContext, ToolError, ToolUpdateSink};
use serde_json::{Value, json, value::RawValue};

use super::{number, percent_encode, store_error, tool_json};
use crate::index::{MemorySearchOptions, SearchIndex};
use crate::model::{MemoryCategory, MemoryTarget};
use crate::{parse_json, raw_json};

const MEMORY_SEARCH_DESCRIPTION: &str = r#"Search extended memory store for relevant entries. Use this when you need context beyond what's in the system prompt — the extended store has unlimited capacity and is searchable.

Use cases:
- Find memories about a specific topic: "What do I know about auth setup?"
- Search legacy project-attributed memories: "What conventions were saved for project X?"
- Find user preferences: "What are the user's testing preferences?"
- Search for past failures: "memory_search('auth', category='failure')"

target="project" returns only legacy project-attributed entries; combine with project to search a named project. These entries remain searchable for migration compatibility but are read-only.

Returns matching memory entries with their scope and dates. Global memory/user targets can be passed to memory(action='replace') and memory(action='remove'); legacy project entries cannot be mutated through the memory tool."#;

pub(super) struct MemorySearchTool {
    index: Arc<SearchIndex>,
}

impl MemorySearchTool {
    pub(super) fn new(index: Arc<SearchIndex>) -> Self {
        Self { index }
    }
}

#[async_trait]
impl Tool for MemorySearchTool {
    fn spec(&self) -> ToolSpec {
        let parameters = json!({
            "type": "object",
            "properties": {
                "query": { "type": "string", "description": "Search query. Use natural language or specific terms." },
                "project": { "type": "string", "description": "Filter by project name. Pass null for global memories only." },
                "target": { "type": "string", "enum": ["memory", "user", "failure", "project"], "description": "Filter by target type: memory, user, failure, or project-attributed memories." },
                "category": { "type": "string", "enum": ["failure", "correction", "insight", "preference", "convention", "tool-quirk"], "description": "Filter by memory category." },
                "limit": { "type": "number", "description": "Maximum results to return (default: 10, max: 20)." }
            },
            "required": ["query"],
            "additionalProperties": false
        });
        ToolSpec {
            output_schema: None,
            constrained_sampling: None,
            name: "memory_search".to_string(),
            label: "Memory Search".to_string(),
            description: MEMORY_SEARCH_DESCRIPTION.to_string(),
            parameters: raw_json(&parameters),
            execution_mode: ToolExecutionMode::Sequential,
            prompt_snippet: Some("Search extended memory store (unlimited capacity)".to_string()),
            prompt_guidelines: vec![
                "Use memory_search when you need context beyond what is in the system prompt.".to_string(),
                "Use memory_search to find project-specific memories or user preferences.".to_string(),
                "Use memory_search with category filter to find specific types of memories (failure, correction, insight, etc.).".to_string(),
            ],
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
        let Some(query) = input
            .get("query")
            .and_then(Value::as_str)
            .filter(|query| !query.trim().is_empty())
        else {
            return Ok(tool_json(
                "query is required",
                json!({"success":false,"message":"query is required"}),
                true,
            ));
        };
        if self.index.indexed_memory_count().map_err(store_error)? == 0 {
            return Ok(tool_json(
                "No memories in extended store yet. Use memory(action='add') to store memories.",
                json!({"success":false,"message":"No memories in extended store yet. Use memory(action='add') to store memories."}),
                true,
            ));
        }
        let project = if input.get("project").is_some_and(Value::is_null) {
            Some(None)
        } else {
            input
                .get("project")
                .and_then(Value::as_str)
                .map(|value| Some(value.to_string()))
        };
        let options = MemorySearchOptions {
            project,
            target: input
                .get("target")
                .and_then(Value::as_str)
                .map(MemoryTarget::parse)
                .transpose()
                .map_err(store_error)?,
            category: input
                .get("category")
                .and_then(Value::as_str)
                .and_then(MemoryCategory::parse),
            limit: number(&input, "limit", 10, 1, 20),
        };
        let hits = self
            .index
            .search_memories(query, &options)
            .map_err(store_error)?;
        if hits.is_empty() {
            return Ok(tool_json(
                format!(
                    "No memories found matching \"{query}\". Try a different search term or broader query."
                ),
                json!({"success":true,"count":0,"message":format!("No memories found matching \"{query}\". Try a different search term or broader query.")}),
                false,
            ));
        }
        let mut output = format!("Found {} memories matching \"{query}\":\n\n", hits.len());
        for hit in &hits {
            let mutation_target = if hit.target == MemoryTarget::Project {
                MemoryTarget::Project
            } else {
                hit.target
            };
            let scope = hit.project.as_ref().map_or_else(
                || "global".to_string(),
                |project| format!("project:{}", percent_encode(project)),
            );
            let icon = match hit.target {
                MemoryTarget::User => "👤",
                MemoryTarget::Failure => "⚠️",
                MemoryTarget::Memory | MemoryTarget::Project => "🧠",
            };
            let category = hit
                .category
                .map(|category| format!(" [{}]", category.as_str()))
                .unwrap_or_default();
            output.push_str(&format!(
                "{icon} scope={scope} [target={}]{} {}\n   Created: {} | Last used: {}\n\n",
                mutation_target.as_str(),
                category,
                hit.content,
                hit.created,
                hit.last_referenced
            ));
        }
        let output = output.trim().to_string();
        Ok(tool_json(
            output.clone(),
            json!({"success":true,"count":hits.len(),"output":output}),
            false,
        ))
    }
}
