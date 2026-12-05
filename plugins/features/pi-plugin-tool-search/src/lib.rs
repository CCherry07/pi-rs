#![forbid(unsafe_code)]

//! Generic discovery of deferred tools through the current run's visible catalog.
//!
//! Search requests additions through the ordinary tool-result contract. The agent loop owns
//! activation, and session machinery owns recording and restoring the resulting selection.

mod ranker;

pub use ranker::{
    Bm25Ranker, ToolSearchDocument, ToolSearchMatch, create_tool_search_document, tokenize,
};

use std::sync::Arc;

use async_trait::async_trait;
use pi_core::{PluginId, ToolCallId, ToolExecutionMode, ToolResult, ToolSpec};
use pi_plugin::{
    FrameStyle, Plugin, Presentation, PresentationDensity, PresentationIconSet, RegisterContext,
    SemanticColor, StyleColor, Tool, ToolContext, ToolError, ToolPresentationContext,
    ToolPresenter, ToolUpdateSink, ViewBlock, ViewLine, ViewSpan, ViewStyle,
};
use serde_json::{Value, json, value::RawValue};

pub const TOOL_SEARCH_TOOL_NAME: &str = "tool_search";
pub const DEFAULT_TOOL_SEARCH_LIMIT: usize = 8;
pub const TOOL_SEARCH_DESCRIPTION: &str = "# Tool discovery\n\nSearches over deferred tool metadata with BM25 and exposes matching tools for the next model call.\n\nSome of the tools, such as tools of MCP servers, may not have been provided to you upfront, and you should use this tool (`tool_search`) to search for the required tools. For MCP tool discovery, always use `tool_search`.";

/// Registers the generic search tool. Product composition chooses whether it starts active.
#[derive(Debug, Default)]
pub struct ToolSearchPlugin;

/// First-party [`ToolPresenter`] for `tool_search` discovery calls.
pub struct ToolSearchPresenter;

impl ToolPresenter for ToolSearchPresenter {
    fn matches_tool(&self, tool_name: &str) -> bool {
        tool_name == TOOL_SEARCH_TOOL_NAME
    }

    fn present_tool(
        &self,
        ctx: &ToolPresentationContext<'_>,
        _next: &dyn Fn() -> Option<Presentation>,
    ) -> Option<Presentation> {
        let ascii = ctx.preferences.icon_set == PresentationIconSet::Ascii;
        let compact = ctx.preferences.density == PresentationDensity::Compact;
        let sep = if ascii { " | " } else { " · " };
        let query = ctx
            .args
            .get("query")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();

        let mut header_spans = vec![
            ViewSpan::styled(
                TOOL_SEARCH_TOOL_NAME,
                ViewStyle::slot("tool.title", SemanticColor::ToolTitle).bold(),
            ),
            ViewSpan::raw(" "),
            ViewSpan::styled(
                format!("\"{query}\""),
                ViewStyle::slot("tool.pattern", SemanticColor::Accent),
            ),
        ];
        if let Some(limit) = ctx.args.get("limit").and_then(Value::as_u64) {
            header_spans.push(ViewSpan::styled(
                format!(" (limit {limit})"),
                ViewStyle::semantic(SemanticColor::Dim),
            ));
        }

        let loaded: Vec<&str> = ctx
            .details()
            .and_then(|d| d.get("loaded"))
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        if !ctx.is_partial() && !ctx.is_error {
            let word = if loaded.len() == 1 { "tool" } else { "tools" };
            header_spans.push(ViewSpan::styled(
                format!("{sep}{} {word}", loaded.len()),
                ViewStyle::semantic(SemanticColor::Muted),
            ));
        }

        let mut body = Vec::new();
        if ctx.is_error {
            let err = extract_result_text(ctx);
            let msg = if err.trim().is_empty() {
                ctx.error_message.unwrap_or("Search failed")
            } else {
                err.trim()
            };
            body.push(ViewBlock::Line(ViewLine::default()));
            body.push(ViewBlock::Paragraph {
                text: msg.to_string(),
                style: ViewStyle::semantic(SemanticColor::Error),
                max_lines: None,
                tail: false,
            });
        } else if ctx.expanded {
            let output = extract_result_text(ctx);
            if !output.trim().is_empty() {
                body.push(ViewBlock::Line(ViewLine::default()));
                body.push(ViewBlock::Paragraph {
                    text: output.trim().to_string(),
                    style: ViewStyle::semantic(SemanticColor::ToolOutput),
                    max_lines: None,
                    tail: false,
                });
            }
        } else if !loaded.is_empty() {
            let max_show = if compact { 4 } else { 8 };
            let mut summary = loaded
                .iter()
                .take(max_show)
                .copied()
                .collect::<Vec<_>>()
                .join(", ");
            if loaded.len() > max_show {
                summary.push_str(&format!(" (+{} more)", loaded.len() - max_show));
            }
            body.push(ViewBlock::Line(ViewLine::default()));
            body.push(ViewBlock::Line(ViewLine::new(vec![
                ViewSpan::styled("loaded ", ViewStyle::semantic(SemanticColor::Dim)),
                ViewSpan::styled(summary, ViewStyle::semantic(SemanticColor::ToolOutput)),
            ])));
        } else if !ctx.is_partial() {
            body.push(ViewBlock::Line(ViewLine::default()));
            body.push(ViewBlock::Line(ViewLine::new(vec![ViewSpan::styled(
                "No matching tools found.",
                ViewStyle::semantic(SemanticColor::Dim),
            )])));
        }

        let bg = if ctx.is_partial() {
            SemanticColor::ToolPendingBg
        } else if ctx.is_error {
            SemanticColor::ToolErrorBg
        } else {
            SemanticColor::ToolSuccessBg
        };
        Some(Presentation {
            frame: FrameStyle::Boxed {
                bg: Some(StyleColor::semantic(bg)),
            },
            icon: None,
            header: ViewLine::new(header_spans),
            body,
            footer: None,
            collapsible: true,
        })
    }
}

fn extract_result_text(ctx: &ToolPresentationContext<'_>) -> String {
    if let Some(res) = ctx.render_result
        && let Some(blocks) = res.get("content").and_then(Value::as_array)
    {
        let texts: Vec<&str> = blocks
            .iter()
            .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|b| b.get("text").and_then(Value::as_str))
            .collect();
        if !texts.is_empty() {
            return texts.join("\n").replace('\r', "");
        }
    }
    ctx.fallback_output
        .map(|s| s.replace('\r', ""))
        .unwrap_or_default()
}

#[pi_plugin::plugin]
impl Plugin for ToolSearchPlugin {
    fn id(&self) -> PluginId {
        PluginId::new("tool-search")
    }

    fn register(&self, context: &mut RegisterContext<'_>) -> pi_plugin::Result<()> {
        context.register_tool(tool_search_tool())?;
        context.register_tool_presenter(Arc::new(ToolSearchPresenter));
        Ok(())
    }
}

/// A standalone tool for hosts that assemble a registry without `ToolSearchPlugin`.
pub fn tool_search_tool() -> Arc<dyn Tool> {
    Arc::new(ToolSearchTool)
}

struct ToolSearchTool;

#[async_trait]
impl Tool for ToolSearchTool {
    fn model_only(&self) -> bool {
        true
    }

    fn reaches_tools(&self) -> bool {
        true
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            output_schema: None,
            constrained_sampling: None,
            name: TOOL_SEARCH_TOOL_NAME.into(),
            label: TOOL_SEARCH_TOOL_NAME.into(),
            description: TOOL_SEARCH_DESCRIPTION.into(),
            parameters: raw_json(json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "Search query for deferred tools."},
                    "limit": {"type": "number", "description": "Maximum number of tools to return. Defaults to 8."}
                },
                "required": ["query"]
            })),
            // A search changes the next request's active selection.
            execution_mode: ToolExecutionMode::Sequential,
            prompt_snippet: Some(
                "Search for tools that are not loaded yet and load the matches".into(),
            ),
            prompt_guidelines: Vec::new(),
        }
    }

    fn validate_arguments(&self, input: &Arc<RawValue>) -> Result<(), ToolError> {
        parse_input(&decode_input(input)?).map(|_| ())
    }

    async fn execute(
        &self,
        context: ToolContext,
        _tool_call_id: ToolCallId,
        input: Arc<RawValue>,
        _updates: ToolUpdateSink,
    ) -> Result<ToolResult, ToolError> {
        context.signal().check().map_err(|_| ToolError::Aborted)?;
        let input = decode_input(&input)?;
        let (query, limit) = parse_input(&input)?;
        let candidates = context.discoverable_tools();
        let documents = candidates
            .iter()
            .map(|tool| create_tool_search_document(&tool.spec, tool.discovery.namespace.as_ref()))
            .collect::<Vec<_>>();
        let matches = Bm25Ranker::default().rank(query, &documents, limit);
        let loaded = matches
            .iter()
            .map(|found| found.name.clone())
            .collect::<Vec<_>>();
        let text = if loaded.is_empty() {
            "No matching tools found.".into()
        } else {
            let lines = matches
                .iter()
                .map(|found| {
                    let description = candidates
                        .iter()
                        .find(|tool| tool.spec.name == found.name)
                        .map_or("", |tool| tool.spec.description.trim());
                    let first_line = description
                        .split('\n')
                        .next()
                        .unwrap_or("")
                        .trim_end_matches('\r');
                    format!("- {}: {first_line}", found.name)
                })
                .collect::<Vec<_>>()
                .join("\n");
            format!(
                "Loaded {} tool{}. They are available from your next call:\n{lines}",
                loaded.len(),
                if loaded.len() == 1 { "" } else { "s" }
            )
        };
        context.signal().check().map_err(|_| ToolError::Aborted)?;
        Ok(ToolResult {
            structured_content: None,
            details: Some(raw_json(json!({"loaded": loaded}))),
            added_tool_names: Some(loaded),
            ..ToolResult::text(text)
        })
    }
}

fn decode_input(input: &RawValue) -> Result<Value, ToolError> {
    serde_json::from_str(input.get())
        .map_err(|error| ToolError::InvalidArguments(error.to_string()))
}

fn raw_json(value: Value) -> Arc<RawValue> {
    pi_core::json::parse_raw_value(
        &serde_json::to_vec(&value).expect("JSON values always serialize"),
    )
    .expect("serialized JSON value is valid")
}

fn parse_input(input: &Value) -> Result<(&str, usize), ToolError> {
    let object = input
        .as_object()
        .ok_or_else(|| ToolError::InvalidArguments("arguments must be a JSON object".into()))?;
    let query = object
        .get("query")
        .and_then(Value::as_str)
        .ok_or_else(|| ToolError::InvalidArguments("query must be a string".into()))?;
    if query.trim().is_empty() {
        return Err(ToolError::InvalidArguments(
            "query must not be empty".into(),
        ));
    }
    let limit = match object.get("limit") {
        None => DEFAULT_TOOL_SEARCH_LIMIT,
        Some(number) => {
            let limit = number
                .as_f64()
                .filter(|value| value.is_finite() && *value > 0.0 && value.fract() == 0.0)
                .ok_or_else(|| {
                    ToolError::InvalidArguments("limit must be a positive integer".into())
                })?;
            // JavaScript's slice accepts integers beyond the array length. Saturating the
            // conversion keeps that behavior without rejecting a valid, very large limit.
            limit as usize
        }
    };
    Ok((query, limit))
}

#[cfg(test)]
mod tests;
