#![forbid(unsafe_code)]

use async_trait::async_trait;
use pi_core::{PluginId, ToolCallId, ToolResult, ToolSpec};
use pi_plugin::{
    Plugin, Presentation, RegisterContext, SemanticColor, Tool, ToolContext, ToolError,
    ToolPresentationContext, ToolPresenter, ToolUpdateSink, ViewBlock, ViewLine, ViewSpan,
    ViewStyle,
};
use pi_tool_support::presentation::{
    WRITE_COMPACT_PREVIEW_LINES, WRITE_PREVIEW_LINES, arg_str, blank_line_block,
    extract_error_text, more_lines_with_total_hint, preview_limit, push_error_block,
    push_result_images, tool_frame_for_ctx, tool_path_spans, tool_title_span,
    trim_trailing_blank_lines,
};
use pi_tool_support::with_prompt;
use pi_tool_support::{
    execution, json_value, require_str, require_tool_cwd, resolve_to_cwd, spec,
    with_file_mutation_queue,
};
use serde_json::{json, value::RawValue};
use std::sync::Arc;

pub struct WritePlugin;
pub struct WriteTool;
pub struct WritePresenter;

impl ToolPresenter for WritePresenter {
    fn matches_tool(&self, tool_name: &str) -> bool {
        tool_name == "write"
    }

    fn present_tool(
        &self,
        ctx: &ToolPresentationContext<'_>,
        _next: &dyn Fn() -> Option<Presentation>,
    ) -> Option<Presentation> {
        let raw_path = arg_str(ctx.args, "file_path")
            .or_else(|| arg_str(ctx.args, "path"))
            .or(ctx.fallback_detail.map(Ok));
        let path_for_lang = raw_path.as_ref().and_then(|res| res.as_ref().ok()).copied();

        let mut header_spans = vec![tool_title_span("write"), ViewSpan::raw(" ")];
        header_spans.extend(tool_path_spans(raw_path, ctx.cwd, None));
        let header = ViewLine::new(header_spans);
        let mut body = Vec::new();

        match arg_str(ctx.args, "content") {
            Some(Err(())) => {
                body.push(blank_line_block());
                body.push(ViewBlock::Line(ViewLine::new(vec![ViewSpan::styled(
                    "[invalid content arg - expected string]",
                    ViewStyle::semantic(SemanticColor::Error),
                )])));
            }
            Some(Ok(file_content)) if !file_content.is_empty() => {
                let trimmed = trim_trailing_blank_lines(file_content);
                if !trimmed.is_empty() {
                    let all_lines: Vec<&str> = trimmed.split('\n').collect();
                    let total = all_lines.len();
                    let limit = preview_limit(
                        WRITE_PREVIEW_LINES,
                        WRITE_COMPACT_PREVIEW_LINES,
                        ctx.preferences.density,
                    );
                    let max_lines = if ctx.expanded { total } else { limit };
                    let shown = all_lines
                        .iter()
                        .take(max_lines)
                        .copied()
                        .collect::<Vec<_>>()
                        .join("\n");
                    body.push(blank_line_block());
                    body.push(ViewBlock::Code {
                        code: shown,
                        language: path_for_lang.map(ToString::to_string),
                        start_line: None,
                        max_lines: None,
                    });
                    if total > max_lines {
                        body.push(ViewBlock::Line(more_lines_with_total_hint(
                            total - max_lines,
                            total,
                            ctx.expand_hint,
                        )));
                    }
                }
            }
            _ => {}
        }

        if ctx.is_error {
            let err = extract_error_text(ctx);
            if !err.is_empty() {
                push_error_block(&mut body, &err);
            }
        }

        push_result_images(&mut body, ctx.render_result);
        Some(Presentation {
            frame: tool_frame_for_ctx(ctx),
            icon: None,
            header,
            body,
            footer: None,
            collapsible: true,
        })
    }
}

#[pi_plugin::plugin]
impl Plugin for WritePlugin {
    fn id(&self) -> PluginId {
        PluginId::new("write-tool")
    }
    fn register(&self, context: &mut RegisterContext<'_>) -> pi_plugin::Result<()> {
        context.register_tool(Arc::new(WriteTool))?;
        context.register_tool_presenter(Arc::new(WritePresenter));
        Ok(())
    }
}

#[async_trait]
impl Tool for WriteTool {
    fn spec(&self) -> ToolSpec {
        let mut tool = with_prompt(
            spec(
                "write",
                "Write content to a file. Creates the file if it doesn't exist, overwrites if it does. Automatically creates parent directories.",
                json!({
                    "type":"object","properties":{"path":{"type":"string","description":"Path to the file to write (relative or absolute)"},"content":{"type":"string","description":"Content to write to the file"}},
                    "required":["path","content"]
                }),
            ),
            "Create or overwrite files",
            ["Use write only for new files or complete rewrites."],
        );
        tool.constrained_sampling = Some(pi_core::ConstrainedSampling::JsonSchema {
            strict: pi_core::ToolSchemaStrict::Prefer,
        });
        tool
    }
    async fn execute(
        &self,
        context: ToolContext,
        _id: ToolCallId,
        input: Arc<RawValue>,
        _updates: ToolUpdateSink,
    ) -> Result<ToolResult, ToolError> {
        let input = json_value(&input)?;
        let requested = require_str(&input, "path")?.to_string();
        let content = require_str(&input, "content")?.to_string();
        let cwd = require_tool_cwd(&context)?;
        let path = resolve_to_cwd(&cwd, &requested)?;
        with_file_mutation_queue(path.clone(), async move {
            context.signal().check().map_err(|_| ToolError::Aborted)?;
            let created = tokio::fs::create_dir_all(
                path.parent().ok_or_else(|| execution("missing parent"))?,
            )
            .await;
            context.signal().check().map_err(|_| ToolError::Aborted)?;
            created.map_err(|error| execution(error.to_string()))?;
            let written = tokio::fs::write(path, content).await;
            context.signal().check().map_err(|_| ToolError::Aborted)?;
            written.map_err(|error| execution(error.to_string()))?;
            Ok(ToolResult::text(format!(
                "Successfully wrote to {requested}"
            )))
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pi_core::AbortHandle;
    use pi_tool_support::raw_json;
    #[cfg(unix)]
    #[tokio::test]
    async fn writes_large_content_through_symlinks_without_replacing_the_target_inode() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("target");
        let alias = root.path().join("alias");
        let hardlink = root.path().join("hardlink");
        std::fs::write(&path, "before").unwrap();
        std::os::unix::fs::symlink(&path, &alias).unwrap();
        std::fs::hard_link(&path, &hardlink).unwrap();
        let content = "x".repeat(10 * 1024 * 1024 + 1);
        let (_, signal) = AbortHandle::new();
        let (updates, _) = ToolUpdateSink::channel();
        let result = WriteTool
            .execute(
                pi_tool_support::standalone_tool_context(root.path(), signal),
                ToolCallId::new("large"),
                raw_json(json!({"path":"alias", "content":content})),
                updates,
            )
            .await
            .unwrap();
        assert!(
            std::fs::symlink_metadata(alias)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(std::fs::read_to_string(hardlink).unwrap(), content);
        assert_eq!(
            result.content,
            ToolResult::text("Successfully wrote to alias").content
        );
    }

    #[tokio::test]
    async fn creates_parent_and_file() {
        let dir = tempfile::tempdir().unwrap();
        let (_, signal) = AbortHandle::new();
        let (updates, _) = ToolUpdateSink::channel();
        WriteTool
            .execute(
                pi_tool_support::standalone_tool_context(dir.path(), signal),
                ToolCallId::new("1"),
                raw_json(json!({"path":"a/b.txt","content":"ok"})),
                updates,
            )
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a/b.txt")).unwrap(),
            "ok"
        );
    }
}
