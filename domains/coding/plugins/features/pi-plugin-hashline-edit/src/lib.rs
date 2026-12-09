#![forbid(unsafe_code)]

use std::collections::HashSet;
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use pi_core::{PluginId, ToolCallId, ToolResult, ToolSpec};
use pi_plugin::{
    Plugin, Presentation, RegisterContext, Tool, ToolContext, ToolError, ToolPresentationContext,
    ToolPresenter, ToolUpdateSink,
};
use pi_tool_support::{
    ContextDiff, LineEditSpan, MAX_WRITE_BYTES, execution, generate_windowed_line_diff,
    hashline_tag, invalid, json_value, raw_json, require_str, require_tool_cwd, resolve_to_cwd,
    snapshot_and_atomic_replace, spec,
};
use regex::Regex;
use serde::Deserialize;
use serde_json::{Value, json, value::RawValue};

pub struct HashlineEditPlugin;
pub struct HashlineEditTool;
pub struct HashlineEditPresenter;

impl ToolPresenter for HashlineEditPresenter {
    fn matches_tool(&self, tool_name: &str) -> bool {
        tool_name == "hashline_edit"
    }

    fn present_tool(
        &self,
        ctx: &ToolPresentationContext<'_>,
        _next: &dyn Fn() -> Option<Presentation>,
    ) -> Option<Presentation> {
        Some(pi_tool_support::presentation::present_edit_tool(ctx))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Operation {
    Replace,
    Prepend,
    Append,
}

impl Operation {
    const fn precedence(self) -> u8 {
        match self {
            Self::Replace => 0,
            Self::Append => 1,
            Self::Prepend => 2,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct EditOp {
    op: Operation,
    pos: Option<String>,
    end: Option<String>,
    lines: Option<Value>,
}
struct Resolved {
    op: Operation,
    start: usize,
    end: usize,
    lines: Vec<String>,
}

#[pi_plugin::plugin]
impl Plugin for HashlineEditPlugin {
    fn id(&self) -> PluginId {
        PluginId::new("hashline-edit-tool")
    }
    fn register(&self, c: &mut RegisterContext<'_>) -> pi_plugin::Result<()> {
        c.register_tool(Arc::new(HashlineEditTool))?;
        c.register_tool_presenter(Arc::new(HashlineEditPresenter));
        Ok(())
    }
}

#[async_trait]
impl Tool for HashlineEditTool {
    fn spec(&self) -> ToolSpec {
        spec(
            "hashline_edit",
            "Apply stale-safe replace/prepend/append edits using LINE#HASH anchors from read(hashline=true).",
            json!({
                "type":"object","properties":{"path":{"type":"string","description":"Path to the file to edit (relative or absolute)"},"edits":{"type":"array","items":{"type":"object","properties":{
                    "op":{"type":"string","enum":["replace","prepend","append"]},"pos":{"type":"string"},"end":{"type":"string"},"lines":{}
                },"required":["op"],"additionalProperties":false}}},"required":["path","edits"],"additionalProperties":false
            }),
        )
    }

    async fn execute(
        &self,
        context: ToolContext,
        _id: ToolCallId,
        input: Arc<RawValue>,
        _updates: ToolUpdateSink,
    ) -> Result<ToolResult, ToolError> {
        let input = json_value(&input)?;
        context.signal().check().map_err(|_| ToolError::Aborted)?;
        let requested = require_str(&input, "path")?;
        let edits: Vec<EditOp> = serde_json::from_value(
            input
                .get("edits")
                .cloned()
                .ok_or_else(|| invalid("edits is required"))?,
        )
        .map_err(|e| invalid(e.to_string()))?;
        if edits.is_empty() {
            return Err(invalid("no edits provided"));
        }
        let cwd = require_tool_cwd(&context)?;
        let path = resolve_to_cwd(&cwd, requested)?;
        let metadata = tokio::fs::symlink_metadata(&path)
            .await
            .map_err(|e| execution(e.to_string()))?;
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return Err(execution("target must be a regular non-symlink file"));
        }
        if metadata.len() > MAX_WRITE_BYTES as u64 {
            return Err(execution("file is too large"));
        }
        let original = tokio::fs::read(&path)
            .await
            .map_err(|e| execution(e.to_string()))?;
        let prepared = prepare_hashline_edits(&original, edits, || {
            context.signal().check().map_err(|_| ToolError::Aborted)
        })?;
        context.signal().check().map_err(|_| ToolError::Aborted)?;
        let path_copy = path.clone();
        let bytes = prepared.output_bytes;
        tokio::task::spawn_blocking(move || {
            snapshot_and_atomic_replace(&path_copy, &original, &bytes)
        })
        .await
        .map_err(|e| execution(e.to_string()))?
        .map_err(|e| execution(e.to_string()))?;
        let mut result = ToolResult::text(format!(
            "Successfully applied hashline edits to {requested}."
        ));
        result.details = Some(raw_json(json!({
            "diff": prepared.context_diff.diff,
            "firstChangedLine": prepared.context_diff.first_changed_line,
        })));
        Ok(result)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HashlineEditPreview {
    pub diff: String,
    pub first_changed_line: Option<usize>,
}

struct PreparedHashlineEdit {
    output_bytes: Vec<u8>,
    context_diff: ContextDiff,
}

fn prepare_hashline_edits(
    original: &[u8],
    edits: Vec<EditOp>,
    check_abort: impl Fn() -> Result<(), ToolError>,
) -> Result<PreparedHashlineEdit, ToolError> {
    let content = std::str::from_utf8(original).map_err(|_| execution("file is not UTF-8"))?;
    let had_bom = content.starts_with('\u{feff}');
    let without_bom = content.strip_prefix('\u{feff}').unwrap_or(content);
    let ending = if without_bom.contains("\r\n") {
        "\r\n"
    } else if without_bom.contains('\r') {
        "\r"
    } else {
        "\n"
    };
    let normalized = without_bom.replace("\r\n", "\n").replace('\r', "\n");
    let trailing_newline = normalized.ends_with('\n');
    let mut old_lines = normalized.split('\n').map(String::from).collect::<Vec<_>>();
    if trailing_newline {
        old_lines.pop();
    }
    if old_lines.is_empty() {
        old_lines.push(String::new());
    }
    let mut resolved = Vec::new();
    let mut seen = HashSet::new();
    for edit in edits {
        check_abort()?;
        let replacement = extract_lines(edit.lines.as_ref())
            .into_iter()
            .map(|line| strip_prefix(&line).to_string())
            .collect::<Vec<_>>();
        let start = match (&edit.pos, edit.op) {
            (Some(anchor), _) => validate_anchor(anchor, &old_lines, had_bom)?,
            (None, Operation::Prepend) => 0,
            (None, Operation::Append) => old_lines.len().saturating_sub(1),
            (None, Operation::Replace) => return Err(invalid("replace requires pos")),
        };
        let end = match &edit.end {
            Some(anchor) => validate_anchor(anchor, &old_lines, had_bom)?,
            None => start,
        };
        if end < start {
            return Err(invalid("end anchor precedes pos anchor"));
        }
        let key = (edit.op, start, end, replacement.clone());
        if seen.insert(key) {
            resolved.push(Resolved {
                op: edit.op,
                start,
                end,
                lines: replacement,
            });
        }
    }
    resolved.sort_by(|a, b| {
        b.start
            .cmp(&a.start)
            .then_with(|| a.op.precedence().cmp(&b.op.precedence()))
    });
    for i in 0..resolved.len() {
        for j in i + 1..resolved.len() {
            if resolved[i].start <= resolved[j].end && resolved[j].start <= resolved[i].end {
                return Err(invalid("overlapping edits; combine them"));
            }
        }
    }
    let mut file_lines = old_lines.clone();
    let mut changed = false;
    let mut reverse_spans = Vec::with_capacity(resolved.len());
    for edit in resolved {
        match edit.op {
            Operation::Replace => {
                if file_lines[edit.start..=edit.end] != edit.lines {
                    let new_len = edit.lines.len();
                    file_lines.splice(edit.start..=edit.end, edit.lines);
                    reverse_spans.push(LineEditSpan {
                        old_start: edit.start,
                        old_end: edit.end + 1,
                        new_len,
                    });
                    changed = true;
                }
            }
            Operation::Prepend => {
                if !edit.lines.is_empty() {
                    let new_len = edit.lines.len();
                    file_lines.splice(edit.start..edit.start, edit.lines);
                    reverse_spans.push(LineEditSpan {
                        old_start: edit.start,
                        old_end: edit.start,
                        new_len,
                    });
                    changed = true;
                }
            }
            Operation::Append => {
                if !edit.lines.is_empty() {
                    let new_len = edit.lines.len();
                    let insert_at = edit.start + 1;
                    file_lines.splice(insert_at..insert_at, edit.lines);
                    reverse_spans.push(LineEditSpan {
                        old_start: insert_at,
                        old_end: insert_at,
                        new_len,
                    });
                    changed = true;
                }
            }
        }
    }
    if !changed {
        return Err(execution("no changes made; all edits were no-ops"));
    }
    reverse_spans.reverse();
    let context_diff =
        generate_windowed_line_diff(&old_lines, &file_lines, trailing_newline, &reverse_spans, 4);

    let mut new_normalized = file_lines.join("\n");
    if trailing_newline {
        new_normalized.push('\n');
    }
    let mut output = new_normalized;
    if ending != "\n" {
        output = output.replace('\n', ending);
    }
    if had_bom {
        output.insert(0, '\u{feff}');
    }
    if output.len() > MAX_WRITE_BYTES {
        return Err(execution("edited file is too large"));
    }
    Ok(PreparedHashlineEdit {
        output_bytes: output.into_bytes(),
        context_diff,
    })
}

/// Side-effect-free `hashline_edit` diff preview used by the interactive TUI once arguments are complete.
/// Returns `None` when `args` does not yet contain a renderable `(path, edits)` payload.
pub fn compute_hashline_edit_preview(
    cwd: &std::path::Path,
    args: &Value,
) -> Option<Result<HashlineEditPreview, String>> {
    let object = args.as_object()?;
    let requested = object
        .get("path")
        .or_else(|| object.get("file_path"))
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())?;
    let array = object
        .get("edits")
        .and_then(Value::as_array)
        .filter(|items| !items.is_empty())?;
    let edits: Vec<EditOp> = serde_json::from_value(Value::Array(array.clone())).ok()?;

    let result = (|| -> Result<HashlineEditPreview, String> {
        let path = resolve_to_cwd(cwd, requested).map_err(|e| e.to_string())?;
        let metadata =
            std::fs::symlink_metadata(&path).map_err(|e| execution(e.to_string()).to_string())?;
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return Err(execution("target must be a regular non-symlink file").to_string());
        }
        if metadata.len() > MAX_WRITE_BYTES as u64 {
            return Err(execution("file is too large").to_string());
        }
        let original = std::fs::read(&path).map_err(|e| execution(e.to_string()).to_string())?;
        let prepared =
            prepare_hashline_edits(&original, edits, || Ok(())).map_err(|e| e.to_string())?;
        Ok(HashlineEditPreview {
            diff: prepared.context_diff.diff,
            first_changed_line: prepared.context_diff.first_changed_line,
        })
    })();
    Some(result)
}

fn tag_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[\s>+\-]*(\d+)\s*#\s*([ZPMQVRWSNKTXJBYH]{2})").unwrap())
}
fn prefix_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[\s>+\-]*\d+\s*#\s*[ZPMQVRWSNKTXJBYH]{2}\s*:").unwrap())
}
fn strip_prefix(line: &str) -> &str {
    prefix_regex()
        .find(line)
        .map_or(line, |found| &line[found.end()..])
}
fn validate_anchor(anchor: &str, lines: &[String], had_bom: bool) -> Result<usize, ToolError> {
    let caps = tag_regex()
        .captures(anchor)
        .ok_or_else(|| invalid(format!("invalid anchor: {anchor}")))?;
    let line: usize = caps[1]
        .parse()
        .map_err(|_| invalid("invalid line number"))?;
    if line == 0 || line > lines.len() {
        return Err(invalid(format!("line {line} out of range")));
    }
    let actual = hashline_tag(line - 1, &lines[line - 1], had_bom);
    if actual != format!("{}#{}", line, &caps[2]) {
        return Err(execution(format!(
            "hash mismatch at line {line}; actual is {actual}. Re-read the file."
        )));
    }
    Ok(line - 1)
}
fn extract_lines(value: Option<&Value>) -> Vec<String> {
    match value {
        None | Some(Value::Null) => vec![],
        Some(Value::String(value)) => value
            .replace("\r\n", "\n")
            .replace('\r', "\n")
            .split('\n')
            .map(String::from)
            .collect(),
        Some(Value::Array(values)) => values
            .iter()
            .map(|v| v.as_str().map_or_else(|| v.to_string(), String::from))
            .collect(),
        Some(value) => vec![value.to_string()],
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use pi_core::AbortHandle;
    #[test]
    fn operation_deserializes_known_values_and_rejects_unknown_values() {
        assert_eq!(
            serde_json::from_str::<Operation>("\"replace\"").unwrap(),
            Operation::Replace
        );
        assert_eq!(
            serde_json::from_str::<Operation>("\"prepend\"").unwrap(),
            Operation::Prepend
        );
        assert_eq!(
            serde_json::from_str::<Operation>("\"append\"").unwrap(),
            Operation::Append
        );
        assert!(serde_json::from_str::<Operation>("\"delete\"").is_err());
    }

    #[tokio::test]
    async fn applies_bottom_up() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("a");
        std::fs::write(&path, "one\ntwo\nthree\n").unwrap();
        let a = hashline_tag(0, "one", false);
        let c = hashline_tag(2, "three", false);
        let (_, signal) = AbortHandle::new();
        let (updates, _) = ToolUpdateSink::channel();
        let result = HashlineEditTool
            .execute(
                pi_tool_support::standalone_tool_context(d.path(), signal),
                ToolCallId::new("1"),
                raw_json(json!({"path":"a","edits":[{"op":"replace","pos":a,"lines":"ONE"},{"op":"append","pos":c,"lines":["four"]}]})),
                updates,
            )
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "ONE\ntwo\nthree\nfour\n"
        );
        let details: Value = serde_json::from_str(result.details.as_ref().unwrap().get()).unwrap();
        let diff = details.get("diff").and_then(Value::as_str).unwrap();
        assert!(diff.contains("-1 one"));
        assert!(diff.contains("+1 ONE"));
        assert!(diff.contains("+4 four"));
        assert_eq!(
            details.get("firstChangedLine").and_then(Value::as_u64),
            Some(1)
        );
    }

    #[tokio::test]
    async fn rejects_a_stale_anchor_without_mutating_the_file() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("stale.txt");
        std::fs::write(&path, "one\ntwo\n").unwrap();
        let stale = hashline_tag(0, "one", false);
        let changed = "changed elsewhere\ntwo\n";
        std::fs::write(&path, changed).unwrap();

        let (_, signal) = AbortHandle::new();
        let (updates, _) = ToolUpdateSink::channel();
        let error = HashlineEditTool
            .execute(
                pi_tool_support::standalone_tool_context(directory.path(), signal),
                ToolCallId::new("stale"),
                raw_json(json!({"path":"stale.txt","edits":[{"op":"replace","pos":stale,"lines":"ONE"}]})),
                updates,
            )
            .await
            .unwrap_err();

        assert!(error.to_string().contains("hash mismatch at line 1"));
        assert!(error.to_string().contains("Re-read the file"));
        assert_eq!(std::fs::read_to_string(path).unwrap(), changed);
    }

    #[test]
    fn compute_hashline_edit_preview_validates_without_mutating_file_and_ignores_incomplete_args() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("preview.rs");
        let original = "fn demo() -> usize {\n    1\n}\n";
        std::fs::write(&path, original).unwrap();

        assert!(
            compute_hashline_edit_preview(dir.path(), &json!({"path": "preview.rs"})).is_none()
        );

        let anchor = hashline_tag(1, "    1", false);
        let preview = compute_hashline_edit_preview(
            dir.path(),
            &json!({
                "path": "preview.rs",
                "edits": [{ "op": "replace", "pos": anchor, "lines": "    42" }]
            }),
        )
        .expect("complete args")
        .expect("valid preview");
        assert!(preview.diff.contains("-2     1"), "{}", preview.diff);
        assert!(preview.diff.contains("+2     42"), "{}", preview.diff);
        assert_eq!(preview.first_changed_line, Some(2));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);

        let stale = compute_hashline_edit_preview(
            dir.path(),
            &json!({
                "path": "preview.rs",
                "edits": [{ "op": "replace", "pos": "2#ZZ", "lines": "    99" }]
            }),
        )
        .expect("complete args")
        .expect_err("stale anchor should fail preflight");
        assert!(stale.contains("hash mismatch at line 2"), "{stale}");
    }
}
