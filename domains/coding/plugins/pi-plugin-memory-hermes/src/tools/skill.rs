//! `skill_view`, `skills_list`, and `skill_manage` tool adapters over `SkillLibraryStore`.

use std::sync::Arc;

use async_trait::async_trait;
use pi_core::{ToolCallId, ToolExecutionMode, ToolResult, ToolSpec};
use pi_plugin::{RegisterContext, Tool, ToolContext, ToolError, ToolUpdateSink};
use serde_json::{Value, json, value::RawValue};

use super::{optional_string, string_array, tool_json};
use crate::config::SKILL_TOOL_DESCRIPTION;
use crate::review::execution::{HermesRunState, HermesRuns};
use crate::skills::{
    SkillCreate, SkillDocument, SkillError, SkillLibraryStore, SkillUpdate, review_guard,
};
use crate::{parse_json, raw_json};

pub(super) fn register(
    context: &mut RegisterContext<'_>,
    skills: Arc<SkillLibraryStore>,
    runs: Arc<HermesRuns>,
) -> pi_plugin::Result<()> {
    for operation in [
        SkillOperation::View,
        SkillOperation::List,
        SkillOperation::Manage,
    ] {
        context.register_tool(Arc::new(SkillTool {
            skills: Arc::clone(&skills),
            runs: Arc::clone(&runs),
            operation,
        }))?;
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum SkillOperation {
    View,
    List,
    Manage,
}

struct SkillTool {
    skills: Arc<SkillLibraryStore>,
    runs: Arc<HermesRuns>,
    operation: SkillOperation,
}

#[async_trait]
impl Tool for SkillTool {
    fn spec(&self) -> ToolSpec {
        let (name, label, description, parameters, snippet, guidelines) = match self.operation {
            SkillOperation::View => (
                "skill_view",
                "View Skill",
                "Read a skill before using or changing it.".into(),
                json!({"type":"object","properties":{"name":{"type":"string"},"skill_id":{"type":"string"},"file_path":{"type":"string"}}}),
                "Read current skill content.",
                Vec::new(),
            ),
            SkillOperation::List => (
                "skills_list",
                "List Skills",
                "List available procedural skills.".into(),
                json!({"type":"object","properties":{}}),
                "Discover existing reusable skills.",
                Vec::new(),
            ),
            SkillOperation::Manage => (
                "skill_manage",
                "Skill Manager",
                SKILL_TOOL_DESCRIPTION.to_string(),
                json!({"type":"object","properties":{"action":{"type":"string","enum":["create","view","patch","update","edit","delete","write_file","remove_file"],"description":"The skill action to perform."},"name":{"type":"string","description":"Skill name for create. e.g., 'debug-typescript-errors'."},"skill_id":{"type":"string","description":"Stable skill id for view/patch/update/delete. e.g., 'global:debug-typescript-errors' or 'project:my-repo:release-app'. Legacy alias 'edit' also accepts this field."},"description":{"type":"string","description":"One-line description of when to use this skill. Required for create; optional for update/edit."},"scope":{"type":"string","enum":["global","project"],"description":"Required for create. Use 'global' for portable procedures and 'project' for repo-specific workflows."},"section":{"type":"string","description":"Required for patch. Section header to patch. e.g., 'Procedure', 'Pitfalls', 'Verification', 'When to Use'."},"file_path":{"type":"string"},"old_string":{"type":"string"},"new_string":{"type":"string"},"absorbed_into":{"type":"string"},"content":{"type":"string","description":"Raw markdown body for create/update/edit, or Markdown section body for patch. Prefer structured fields over free-form content when possible. For patch, JSON arrays are auto-coerced for list sections; JSON objects are rejected."},"when_to_use":{"type":"string","description":"Structured create/update/edit field, or structured patch body when section is 'When to Use'."},"procedure_steps":{"type":"array","items":{"type":"string"},"description":"Structured create/update/edit field, or structured patch body when section is 'Procedure'. Ordered concrete steps."},"pitfalls":{"type":"array","items":{"type":"string"},"description":"Structured create/update/edit field, or structured patch body when section is 'Pitfalls'."},"verification_steps":{"type":"array","items":{"type":"string"},"description":"Structured create/update/edit field, or structured patch body when section is 'Verification'."}},"required":["action"],"additionalProperties":true}),
                "Create, inspect, and update reusable procedures and patterns",
                vec![
                    "Use skill_manage after completing complex tasks that required trial and error or multiple tool calls.".to_string(),
                    "Use 'create' to save a new reusable procedure, 'patch' to update a section of an existing skill by skill_id, and 'update' for a full rewrite.".to_string(),
                    "Scope is required on create: choose scope='global' for transferable procedures and scope='project' to write into the trusted Git checkout's .hermes/skills directory when the workflow depends on this repo's paths, scripts, conventions, or deploy steps.".to_string(),
                    "Prefer structured fields for create/update/patch: when_to_use, procedure_steps, pitfalls, and verification_steps. The tool renders valid SKILL.md sections for you.".to_string(),
                    "For patch, pass section plus the matching structured field (e.g. section='Procedure' with procedure_steps). Avoid free-form content that is a JSON array/object string.".to_string(),
                    "Prefer 'update' for multi-section rewrites when patch content would be large or format-unstable.".to_string(),
                    "Use 'view' before patching or updating when you need to inspect an existing skill.".to_string(),
                    "Do NOT use skills for temporary task state — only for durable, reusable procedures.".to_string(),
                ],
            ),
        };
        ToolSpec {
            output_schema: None,
            constrained_sampling: None,
            name: name.to_string(),
            label: label.to_string(),
            description,
            parameters: raw_json(&parameters),
            execution_mode: ToolExecutionMode::Sequential,
            prompt_snippet: Some(snippet.to_string()),
            prompt_guidelines: guidelines,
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
        if matches!(self.operation, SkillOperation::Manage)
            && context.run_id().is_some()
            && run.is_none()
        {
            return Err(ToolError::Execution(
                "Hermes invocation state is unavailable. Start this execution with the matching Hermes plugin; recreate a review after reloading its generation.".into(),
            ));
        }
        let cwd = pi_tool_support::require_tool_cwd(&context)?;
        self.skills.bind_project(&cwd);
        let mapped = match self.operation {
            SkillOperation::View => json!({
                "action": "view",
                "skill_id": input.get("skill_id").or_else(|| input.get("name")),
                "file_path": input.get("file_path")
            }),
            SkillOperation::List => json!({ "action": "view" }),
            SkillOperation::Manage => input,
        };
        let result = self.execute_skill_manage(&context, run.as_deref(), &mapped)?;
        context.signal().check().map_err(|_| ToolError::Aborted)?;
        Ok(result)
    }
}

impl SkillTool {
    fn execute_skill_manage(
        &self,
        context: &ToolContext,
        run: Option<&HermesRunState>,
        input: &Value,
    ) -> Result<ToolResult, ToolError> {
        let review = run.and_then(|run| run.review.as_ref());
        review_guard::execute(
            context,
            &self.skills,
            review,
            run.map_or_default(|r| r.kind),
            run.and_then(|r| r.curator_target.as_ref()),
            input,
            |input| skill_manage(&self.skills, input),
        )
    }
}

fn skill_manage(store: &SkillLibraryStore, input: &Value) -> Result<ToolResult, ToolError> {
    let Some(action) = input
        .get("action")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
    else {
        return Ok(skill_input_error("action is required."));
    };
    match action {
        "create" => {
            let Some(name) = optional_string(input, "name") else {
                return Ok(skill_input_error("name is required for 'create' action."));
            };
            let Some(description) = optional_string(input, "description") else {
                return Ok(skill_input_error(
                    "description is required for 'create' action.",
                ));
            };
            let body = match build_body(input) {
                Ok(Some(body)) => body,
                Ok(None) => {
                    return Ok(skill_input_error(
                        "Either content or structured fields are required. Prefer when_to_use, procedure_steps, pitfalls, and verification_steps for create/update.",
                    ));
                }
                Err(error) => return Ok(skill_input_error(error)),
            };
            let Some(scope_value) = input.get("scope").cloned() else {
                return Ok(skill_input_error(
                    "scope is required for 'create' action. Use 'global' or 'project'.",
                ));
            };
            let scope = match serde_json::from_value(scope_value) {
                Ok(scope) => scope,
                Err(_) => {
                    return Ok(skill_input_error(
                        "scope is required for 'create' action. Use 'global' or 'project'.",
                    ));
                }
            };
            Ok(
                match store.create_skill(SkillCreate {
                    scope,
                    name,
                    description,
                    body,
                }) {
                    Ok(document) => {
                        let label = document.display_name.as_deref().unwrap_or(&document.name);
                        render_skill_mutation(
                            format!(
                                "Skill '{label}' created as a {} skill.",
                                document.scope.as_str()
                            ),
                            &document,
                        )
                    }
                    Err(error) => render_skill_error(error),
                },
            )
        }
        "view" => {
            if let Some(skill_id) = optional_string(input, "skill_id") {
                Ok(match store.view_skill(&skill_id) {
                    Ok(document) => render_skill_document(&document),
                    Err(error) => render_skill_error(error),
                })
            } else {
                Ok(match store.list_skills() {
                    Ok(skills) => {
                        let details = json!({"success":true,"skills":skills.iter().map(skill_index_json).collect::<Vec<_>>()});
                        tool_json(details.to_string(), details, false)
                    }
                    Err(error) => render_skill_error(error),
                })
            }
        }
        "patch" => {
            let Some(skill_id) = optional_string(input, "skill_id") else {
                return Ok(skill_input_error(
                    "skill_id is required for 'patch' action.",
                ));
            };
            let Some(section_text) = optional_string(input, "section") else {
                return Ok(skill_input_error("section is required for 'patch' action."));
            };
            let content = match patch_content(input, &section_text) {
                Ok(content) => content,
                Err(error) => return Ok(skill_input_error(error)),
            };
            Ok(
                match store.patch_skill(&skill_id, &section_text, &content) {
                    Ok(document) => {
                        let label = document.display_name.as_deref().unwrap_or(&document.name);
                        let section = section_text.trim_start_matches('#').trim();
                        render_skill_mutation(
                            format!("Skill '{label}' section '{section}' updated."),
                            &document,
                        )
                    }
                    Err(error) => render_skill_error(error),
                },
            )
        }
        "update" | "edit" => {
            let Some(skill_id) = optional_string(input, "skill_id") else {
                return Ok(skill_input_error(format!(
                    "skill_id is required for '{action}' action."
                )));
            };
            let body_result = build_body(input);
            let description = optional_string(input, "description");
            let body = match body_result {
                Ok(body) => body,
                Err(error) => return Ok(skill_input_error(error)),
            };
            if description.is_none() && body.is_none() {
                return Ok(skill_input_error(format!(
                    "Provide description, content, or structured fields for '{action}'."
                )));
            }
            Ok(
                match store.update_skill(SkillUpdate {
                    skill_id,
                    description,
                    body,
                }) {
                    Ok(document) => {
                        let label = document.display_name.as_deref().unwrap_or(&document.name);
                        render_skill_mutation(format!("Skill '{label}' updated."), &document)
                    }
                    Err(error) => render_skill_error(error),
                },
            )
        }
        "delete" => {
            let Some(skill_id) = optional_string(input, "skill_id") else {
                return Ok(skill_input_error(
                    "skill_id is required for 'delete' action.",
                ));
            };
            Ok(match store.delete_skill(&skill_id) {
                Ok(document) => {
                    let label = document.display_name.as_deref().unwrap_or(&document.name);
                    let details = json!({"success":true,"message":format!("Skill '{label}' deleted."),"fileName":document.file_name,"skillId":document.id,"scope":document.scope.as_str(),"path":document.path});
                    tool_json(details.to_string(), details, false)
                }
                Err(error) => render_skill_error(error),
            })
        }
        other => Ok(skill_input_error(format!(
            "Unknown action '{other}'. Use: create, view, patch, update, delete"
        ))),
    }
}

fn build_body(input: &Value) -> Result<Option<String>, String> {
    if let Some(content) = optional_string(input, "content") {
        return Ok(Some(content));
    }
    let when_to_use = optional_string(input, "when_to_use");
    let procedure_steps = string_array(input, "procedure_steps");
    let pitfalls = string_array(input, "pitfalls");
    let verification_steps = string_array(input, "verification_steps");
    let has_structured = when_to_use.is_some()
        || !procedure_steps.is_empty()
        || !pitfalls.is_empty()
        || !verification_steps.is_empty();
    if !has_structured {
        return Ok(None);
    }
    let when_to_use = when_to_use
        .ok_or_else(|| "when_to_use is required when content is omitted.".to_string())?;
    if procedure_steps.is_empty() {
        return Err("procedure_steps is required when content is omitted.".to_string());
    }
    if verification_steps.is_empty() {
        return Err("verification_steps is required when content is omitted.".to_string());
    }
    let ordered = |items: &[String]| {
        items
            .iter()
            .enumerate()
            .map(|(index, item)| format!("{}. {item}", index + 1))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let pitfalls = if pitfalls.is_empty() {
        "- No notable pitfalls recorded yet.".to_string()
    } else {
        pitfalls
            .iter()
            .map(|item| format!("- {item}"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    Ok(Some(format!(
        "## When to Use\n{when_to_use}\n\n## Procedure\n{}\n\n## Pitfalls\n{pitfalls}\n\n## Verification\n{}",
        ordered(&procedure_steps),
        ordered(&verification_steps)
    )))
}

fn patch_content(input: &Value, section: &str) -> Result<String, String> {
    let section = section
        .trim_start_matches('#')
        .trim()
        .to_ascii_lowercase()
        .replace('_', " ");
    let procedure = string_array(input, "procedure_steps");
    let pitfalls = string_array(input, "pitfalls");
    let verification = string_array(input, "verification_steps");
    let when = optional_string(input, "when_to_use");
    let has_procedure = !procedure.is_empty();
    let has_pitfalls = !pitfalls.is_empty();
    let has_verification = !verification.is_empty();
    if section == "procedure" && has_procedure {
        return list_markdown(&procedure, true);
    }
    if section == "pitfalls" && has_pitfalls {
        return list_markdown(&pitfalls, false);
    }
    if section == "verification" && has_verification {
        return list_markdown(&verification, true);
    }
    if section == "when to use"
        && let Some(when) = when.as_deref()
    {
        return Ok(when.to_string());
    }
    if let Some(content) = optional_string(input, "content") {
        return Ok(content);
    }
    let populated = [
        has_procedure.then_some((procedure.as_slice(), true)),
        has_pitfalls.then_some((pitfalls.as_slice(), false)),
        has_verification.then_some((verification.as_slice(), true)),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>();
    if populated.len() == 1 && when.is_none() {
        return list_markdown(populated[0].0, populated[0].1);
    }
    if populated.is_empty()
        && let Some(when) = when.as_deref()
    {
        return Ok(when.to_string());
    }
    let structured_count = usize::from(has_procedure)
        + usize::from(has_pitfalls)
        + usize::from(has_verification)
        + usize::from(when.is_some());
    if structured_count > 1 {
        return Err("For patch, provide content or exactly one structured field matching the target section (procedure_steps, pitfalls, verification_steps, or when_to_use). Use update for multi-section rewrites.".to_string());
    }
    Err("content or a matching structured field is required for 'patch' action. Prefer procedure_steps/pitfalls/verification_steps/when_to_use.".to_string())
}

fn list_markdown(items: &[String], ordered: bool) -> Result<String, String> {
    if items.is_empty() {
        return Err("a matching non-empty structured field is required for patch".to_string());
    }
    Ok(items
        .iter()
        .enumerate()
        .map(|(index, item)| {
            if ordered {
                format!("{}. {item}", index + 1)
            } else {
                format!("- {item}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n"))
}

fn render_skill_mutation(message: impl Into<String>, skill: &SkillDocument) -> ToolResult {
    let details = json!({"success":true,"message":message.into(),"fileName":skill.file_name,"skillId":skill.id,"scope":skill.scope.as_str(),"path":skill.path});
    tool_json(details.to_string(), details, false)
}

fn skill_input_error(error: impl Into<String>) -> ToolResult {
    let text = json!({"success":false,"error":error.into()}).to_string();
    tool_json(text, json!({}), false)
}

fn render_skill_document(skill: &SkillDocument) -> ToolResult {
    let supporting_files = skill
        .path
        .parent()
        .and_then(|dir| crate::skills::curator::metadata::fingerprint(dir).ok())
        .map(|files| {
            files
                .into_keys()
                .filter(|path| path != "SKILL.md")
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let details = json!({"success":true,"skillId":skill.id,"scope":skill.scope.as_str(),"fileName":skill.file_name,"path":skill.path,"projectName":skill.project_name,"name":skill.name,"displayName":skill.display_name,"description":skill.description,"created":skill.created,"updated":skill.updated,"version":skill.version,"body":skill.body,"supportingFiles":supporting_files});
    tool_json(details.to_string(), details, false)
}

fn skill_index_json(skill: &SkillDocument) -> Value {
    json!({"skillId":skill.id,"scope":skill.scope.as_str(),"fileName":skill.file_name,"path":skill.path,"projectName":skill.project_name,"name":skill.name,"displayName":skill.display_name,"description":skill.description,"created":skill.created,"updated":skill.updated})
}

fn render_skill_error(error: SkillError) -> ToolResult {
    let mut details = json!({"success":false,"error":error.to_string()});
    if let Some((conflict, ids, suggested)) = error.conflict_details()
        && let Some(object) = details.as_object_mut()
    {
        object.insert("conflictType".to_string(), json!(conflict));
        if !ids.is_empty() {
            object.insert("similarSkillIds".to_string(), json!(ids));
        }
        object.insert("suggestedAction".to_string(), json!(suggested));
    }
    tool_json(details.to_string(), details, false)
}
