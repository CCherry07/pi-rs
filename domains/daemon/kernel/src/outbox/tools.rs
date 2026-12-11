use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use pi_core::{ToolCallId, ToolExecutionMode, ToolResult, ToolSpec};
use pi_plugin::channel::{
    ChannelPluginDriver, OutboundAttachment, OutboundAttachmentKind, OutboundLevel, ThreadKey,
};
use pi_plugin::{Tool, ToolContext, ToolError, ToolUpdateSink};
use serde::{Deserialize, Serialize};
use serde_json::{json, value::RawValue};

use crate::{DaemonError, DurableOutbox, OutboxEnqueueRequest, OutboxTarget, RunOutboxContext};

pub const OUTBOX_SEND_TOOL_NAME: &str = "outbox_send";
pub const CHANNEL_THREAD_CONTEXT_TOOL_NAME: &str = "channel_thread_context";

/// Maximum permitted byte size for an outbound image attachment (10 MiB).
pub const MAX_OUTBOUND_IMAGE_BYTES: u64 = 10 * 1024 * 1024;
/// Maximum permitted byte size for an outbound non-image file attachment (30 MiB).
pub const MAX_OUTBOUND_FILE_BYTES: u64 = 30 * 1024 * 1024;
/// Maximum permitted number of attachments per outbound message.
pub const MAX_OUTBOUND_ATTACHMENTS: usize = 8;

const DEFAULT_THREAD_CONTEXT_LIMIT: usize = 20;
const MAX_THREAD_CONTEXT_LIMIT: usize = 100;

/// Optional structured attachment reference accepted by [`OutboxSendTool`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct OutboxAttachmentRef {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

/// Validates a local file path for outbound channel attachment delivery (fail-closed).
///
/// Canonicalizes `raw_path` via [`std::fs::canonicalize`] *before* checking the explicit
/// sensitive-path denylist and `allowed_roots` containment, enforces a non-empty regular file,
/// infers [`OutboundAttachmentKind`] and MIME type from magic header/extension, and checks
/// [`MAX_OUTBOUND_IMAGE_BYTES`] / [`MAX_OUTBOUND_FILE_BYTES`].
pub fn validate_outbound_attachment_path(
    raw_path: &str,
    name: &str,
    allowed_roots: &[PathBuf],
    agent_dir: Option<&Path>,
) -> Result<OutboundAttachment, DaemonError> {
    let trimmed_name = name.trim();
    if trimmed_name.is_empty() {
        return Err(DaemonError::InvalidInput(
            "outbound attachment `name` must not be empty".to_owned(),
        ));
    }
    let trimmed_path = raw_path.trim();
    if trimmed_path.is_empty() || trimmed_path.contains('\0') {
        return Err(DaemonError::InvalidInput(
            "outbound attachment `path` must be a non-empty valid path".to_owned(),
        ));
    }

    let canonical_path = fs::canonicalize(Path::new(trimmed_path)).map_err(|error| {
        DaemonError::InvalidInput(format!(
            "outbound attachment `{trimmed_name}` path could not be resolved: {error}"
        ))
    })?;

    if is_sensitive_attachment_path(&canonical_path, agent_dir) {
        return Err(DaemonError::InvalidInput(format!(
            "outbound attachment `{trimmed_name}` resolves to a denied sensitive path"
        )));
    }

    if allowed_roots.is_empty() {
        return Err(DaemonError::InvalidInput(
            "outbound attachments are denied because no allowed attachment roots are configured"
                .to_owned(),
        ));
    }
    let inside_allowed_root = allowed_roots
        .iter()
        .filter_map(|root| fs::canonicalize(root).ok())
        .any(|canonical_root| canonical_path.starts_with(&canonical_root));
    if !inside_allowed_root {
        return Err(DaemonError::InvalidInput(format!(
            "outbound attachment `{trimmed_name}` resolves outside allowed attachment roots"
        )));
    }

    let metadata = fs::metadata(&canonical_path).map_err(|error| {
        DaemonError::InvalidInput(format!(
            "outbound attachment `{trimmed_name}` metadata unreadable: {error}"
        ))
    })?;
    if !metadata.is_file() {
        return Err(DaemonError::InvalidInput(format!(
            "outbound attachment `{trimmed_name}` must reference a regular file"
        )));
    }
    let size_bytes = metadata.len();
    if size_bytes == 0 {
        return Err(DaemonError::InvalidInput(format!(
            "outbound attachment `{trimmed_name}` must not be empty (0 bytes)"
        )));
    }

    let mut header = [0u8; 16];
    let header_len = {
        let mut file = fs::File::open(&canonical_path).map_err(|error| {
            DaemonError::InvalidInput(format!(
                "outbound attachment `{trimmed_name}` cannot be opened for inspection: {error}"
            ))
        })?;
        file.read(&mut header).map_err(|error| {
            DaemonError::InvalidInput(format!(
                "outbound attachment `{trimmed_name}` header could not be read: {error}"
            ))
        })?
    };

    let (kind, mime_type) =
        classify_outbound_attachment(&header[..header_len], &canonical_path, trimmed_name);
    let max_bytes = match kind {
        OutboundAttachmentKind::Image => MAX_OUTBOUND_IMAGE_BYTES,
        OutboundAttachmentKind::File => MAX_OUTBOUND_FILE_BYTES,
    };
    if size_bytes > max_bytes {
        let kind_label = match kind {
            OutboundAttachmentKind::Image => "image",
            OutboundAttachmentKind::File => "file",
        };
        return Err(DaemonError::InvalidInput(format!(
            "outbound {kind_label} attachment `{trimmed_name}` is {size_bytes} bytes, exceeding the {max_bytes}-byte limit"
        )));
    }

    let canonical_utf8 = canonical_path
        .to_str()
        .ok_or_else(|| {
            DaemonError::InvalidInput(format!(
                "outbound attachment `{trimmed_name}` resolved to a non-UTF-8 path"
            ))
        })?
        .to_owned();

    Ok(OutboundAttachment {
        name: trimmed_name.to_owned(),
        path: canonical_utf8,
        mime_type,
        kind,
    })
}

fn is_sensitive_attachment_path(canonical_path: &Path, agent_dir: Option<&Path>) -> bool {
    let normal_components: Vec<String> = canonical_path
        .components()
        .filter_map(|component| match component {
            Component::Normal(part) => Some(part.to_string_lossy().to_ascii_lowercase()),
            _ => None,
        })
        .collect();

    if normal_components
        .iter()
        .any(|part| part == ".ssh" || part == ".aws")
    {
        return true;
    }

    if let Some(file_name) = normal_components.last().map(String::as_str)
        && (file_name.starts_with(".env")
            || matches!(file_name, "auth.json" | "mcp-auth.json" | "channels.json"))
    {
        return true;
    }

    if normal_components.len() >= 2 {
        let parent = normal_components[normal_components.len() - 2].as_str();
        let file = normal_components[normal_components.len() - 1].as_str();
        if parent == "daemon"
            && matches!(
                file,
                "state.db" | "state.db-wal" | "state.db-shm" | "daemon.lock"
            )
        {
            return true;
        }
    }

    for idx in 0..normal_components.len().saturating_sub(2) {
        if normal_components[idx] == ".pi" && normal_components[idx + 1] == "agent" {
            let tail: Vec<&str> = normal_components[idx + 2..]
                .iter()
                .map(String::as_str)
                .collect();
            if is_sensitive_agent_dir_relative(&tail) {
                return true;
            }
        }
    }

    if let Some(dir) = agent_dir {
        let resolved_agent_dir = canonicalize_or_best_prefix(dir);
        if let Ok(rel) = canonical_path.strip_prefix(&resolved_agent_dir) {
            let rel_parts: Vec<String> = rel
                .components()
                .filter_map(|component| match component {
                    Component::Normal(part) => Some(part.to_string_lossy().to_ascii_lowercase()),
                    _ => None,
                })
                .collect();
            let rel_refs: Vec<&str> = rel_parts.iter().map(String::as_str).collect();
            if is_sensitive_agent_dir_relative(&rel_refs) {
                return true;
            }
        }
    }

    false
}

fn is_sensitive_agent_dir_relative(rel_components: &[&str]) -> bool {
    matches!(
        rel_components,
        ["auth.json"]
            | ["mcp-auth.json"]
            | ["channels.json"]
            | [
                "daemon",
                "state.db" | "state.db-wal" | "state.db-shm" | "daemon.lock"
            ]
    )
}

fn canonicalize_or_best_prefix(path: &Path) -> PathBuf {
    if let Ok(canonical) = fs::canonicalize(path) {
        return canonical;
    }
    let mut current = path.to_path_buf();
    let mut tail = Vec::new();
    while let Some(file_name) = current.file_name().map(std::ffi::OsStr::to_os_string) {
        if let Some(parent) = current.parent() {
            tail.push(file_name);
            current = parent.to_path_buf();
            if let Ok(mut canonical_ancestor) = fs::canonicalize(&current) {
                for segment in tail.into_iter().rev() {
                    canonical_ancestor.push(segment);
                }
                return canonical_ancestor;
            }
        } else {
            break;
        }
    }
    path.to_path_buf()
}

fn classify_outbound_attachment(
    header: &[u8],
    canonical_path: &Path,
    name: &str,
) -> (OutboundAttachmentKind, Option<String>) {
    if let Some(mime) = detect_image_mime_from_magic(header) {
        return (OutboundAttachmentKind::Image, Some(mime.to_owned()));
    }

    let ext = canonical_path
        .extension()
        .and_then(|e| e.to_str())
        .or_else(|| Path::new(name).extension().and_then(|e| e.to_str()))
        .map(str::to_ascii_lowercase);

    if let Some(ext_str) = ext.as_deref() {
        if let Some(mime) = detect_image_mime_from_extension(ext_str) {
            return (OutboundAttachmentKind::Image, Some(mime.to_owned()));
        }
        if let Some(mime) = detect_file_mime_from_extension(ext_str) {
            return (OutboundAttachmentKind::File, Some(mime.to_owned()));
        }
    }

    (OutboundAttachmentKind::File, None)
}

fn detect_image_mime_from_magic(header: &[u8]) -> Option<&'static str> {
    if header.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        return Some("image/png");
    }
    if header.len() >= 3 && header[0] == 0xFF && header[1] == 0xD8 && header[2] == 0xFF {
        return Some("image/jpeg");
    }
    if header.starts_with(b"GIF87a") || header.starts_with(b"GIF89a") {
        return Some("image/gif");
    }
    if header.len() >= 12 && &header[0..4] == b"RIFF" && &header[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    if header.starts_with(&[0x49, 0x49, 0x2A, 0x00])
        || header.starts_with(&[0x4D, 0x4D, 0x00, 0x2A])
    {
        return Some("image/tiff");
    }
    if header.starts_with(&[0x00, 0x00, 0x01, 0x00]) {
        return Some("image/x-icon");
    }
    None
}

fn detect_image_mime_from_extension(ext: &str) -> Option<&'static str> {
    match ext {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        "bmp" => Some("image/bmp"),
        "tif" | "tiff" => Some("image/tiff"),
        "ico" => Some("image/x-icon"),
        _ => None,
    }
}

fn detect_file_mime_from_extension(ext: &str) -> Option<&'static str> {
    match ext {
        "pdf" => Some("application/pdf"),
        "txt" | "log" => Some("text/plain"),
        "md" | "markdown" => Some("text/markdown"),
        "json" => Some("application/json"),
        "csv" => Some("text/csv"),
        "html" | "htm" => Some("text/html"),
        "xml" => Some("application/xml"),
        "yaml" | "yml" => Some("application/yaml"),
        "toml" => Some("application/toml"),
        "svg" => Some("image/svg+xml"),
        "zip" => Some("application/zip"),
        "gz" | "gzip" => Some("application/gzip"),
        "tar" => Some("application/x-tar"),
        "doc" => Some("application/msword"),
        "docx" => Some("application/vnd.openxmlformats-officedocument.wordprocessingml.document"),
        "xls" => Some("application/vnd.ms-excel"),
        "xlsx" => Some("application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"),
        "ppt" => Some("application/vnd.ms-powerpoint"),
        "pptx" => Some("application/vnd.openxmlformats-officedocument.presentationml.presentation"),
        "mp4" => Some("video/mp4"),
        "mp3" => Some("audio/mpeg"),
        "wav" => Some("audio/wav"),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum OutboxSendLevelArg {
    Urgent,
    Digest,
}

impl From<OutboxSendLevelArg> for OutboundLevel {
    fn from(level: OutboxSendLevelArg) -> Self {
        match level {
            OutboxSendLevelArg::Urgent => Self::Urgent,
            OutboxSendLevelArg::Digest => Self::Digest,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct OutboxSendArgs {
    level: OutboxSendLevelArg,
    #[serde(default)]
    title: Option<String>,
    body: String,
    #[serde(default, alias = "topicKey")]
    topic_key: Option<String>,
    #[serde(default)]
    workspace: Option<String>,
    #[serde(default)]
    attachments: Vec<OutboxAttachmentRef>,
}

impl OutboxSendArgs {
    fn parse(raw: &RawValue) -> Result<Self, ToolError> {
        let parsed: Self = serde_json::from_str(raw.get())
            .map_err(|error| ToolError::InvalidArguments(error.to_string()))?;
        if parsed.body.trim().is_empty() {
            return Err(ToolError::InvalidArguments(
                "outbox_send `body` must not be empty".to_owned(),
            ));
        }
        for attachment in &parsed.attachments {
            if attachment.name.trim().is_empty() {
                return Err(ToolError::InvalidArguments(
                    "outbox_send attachment `name` must not be empty".to_owned(),
                ));
            }
            if let Some(path) = attachment.path.as_deref()
                && path.trim().is_empty()
            {
                return Err(ToolError::InvalidArguments(
                    "outbox_send attachment `path` must not be empty when provided".to_owned(),
                ));
            }
        }
        Ok(parsed)
    }
}

/// Host tool `outbox_send` allowing background runs to enqueue graded (`urgent` | `digest`)
/// notifications into [`DurableOutbox`] and record 48-hour anti-nag `topic_key` fingerprints.
#[derive(Clone)]
pub struct OutboxSendTool {
    outbox: DurableOutbox,
    default_run_context: Option<RunOutboxContext>,
}

impl OutboxSendTool {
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

pub fn outbox_send_tool(outbox: DurableOutbox) -> Arc<dyn Tool> {
    Arc::new(OutboxSendTool::new(outbox))
}

#[async_trait]
impl Tool for OutboxSendTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            output_schema: None,
            constrained_sampling: None,
            name: OUTBOX_SEND_TOOL_NAME.into(),
            label: "Outbox Send".into(),
            description: "Enqueue an actionable notification (`urgent` or `digest`) to the user's durable Outbox. Do not call this when a background check finds nothing actionable.".into(),
            parameters: pi_core::json::parse_raw_value(
                &serde_json::to_vec(&json!({
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["level", "body"],
                    "properties": {
                        "level": {
                            "type": "string",
                            "enum": ["urgent", "digest"],
                            "description": "Urgent bypasses Quiet Hours; digest is held and merged during Quiet Hours."
                        },
                        "title": {
                            "type": "string",
                            "description": "Short notification headline."
                        },
                        "body": {
                            "type": "string",
                            "description": "Markdown-formatted notification body."
                        },
                        "topic_key": {
                            "type": "string",
                            "description": "Stable topic fingerprint recorded in the 48h anti-nag ledger."
                        },
                        "workspace": {
                            "type": "string",
                            "description": "Optional workspace identifier associated with this finding."
                        },
                        "attachments": {
                            "type": "array",
                            "maxItems": MAX_OUTBOUND_ATTACHMENTS,
                            "items": {
                                "type": "object",
                                "additionalProperties": false,
                                "required": ["name"],
                                "properties": {
                                    "name": { "type": "string" },
                                    "summary": { "type": "string" },
                                    "reference": { "type": "string" },
                                    "path": {
                                        "type": "string",
                                        "description": "Optional local file path inside an allowed attachment root to upload and attach (Owner sessions only; images <= 10 MiB, files <= 30 MiB)."
                                    }
                                }
                            }
                        }
                    }
                }))
                .expect("serialize outbox_send schema"),
            )
            .expect("parse outbox_send schema"),
            execution_mode: ToolExecutionMode::Sequential,
            prompt_snippet: Some(
                "Send an urgent or digest notification via the durable Outbox when findings are actionable"
                    .into(),
            ),
            prompt_guidelines: Vec::new(),
        }
    }

    fn validate_arguments(&self, input: &Arc<RawValue>) -> Result<(), ToolError> {
        OutboxSendArgs::parse(input).map(|_| ())
    }

    async fn execute(
        &self,
        context: ToolContext,
        _tool_call_id: ToolCallId,
        input: Arc<RawValue>,
        _updates: ToolUpdateSink,
    ) -> Result<ToolResult, ToolError> {
        context.signal().check().map_err(|_| ToolError::Aborted)?;
        let args = OutboxSendArgs::parse(&input)?;

        if args.attachments.len() > MAX_OUTBOUND_ATTACHMENTS {
            return Err(ToolError::Execution(format!(
                "outbox_send accepts at most {MAX_OUTBOUND_ATTACHMENTS} attachments per message (got {})",
                args.attachments.len()
            )));
        }

        let active_run_ctx = context
            .env()
            .get::<RunOutboxContext>()
            .or(self.default_run_context.as_ref());

        let mut outbound_attachments = Vec::new();
        let mut text_notes: Vec<&OutboxAttachmentRef> = Vec::new();
        for attachment in &args.attachments {
            if let Some(raw_path) = attachment.path.as_deref() {
                let Some(run_ctx) = active_run_ctx else {
                    return Err(ToolError::Execution(
                        "outbox_send file attachments require an active Owner run context with allowed attachment roots"
                            .to_owned(),
                    ));
                };
                let validated = validate_outbound_attachment_path(
                    raw_path,
                    &attachment.name,
                    run_ctx.allowed_attachment_roots(),
                    run_ctx.agent_dir(),
                )
                .map_err(|err| ToolError::Execution(err.to_string()))?;
                outbound_attachments.push(validated);
                if attachment
                    .summary
                    .as_deref()
                    .map(str::trim)
                    .is_some_and(|s| !s.is_empty())
                    || attachment
                        .reference
                        .as_deref()
                        .map(str::trim)
                        .is_some_and(|s| !s.is_empty())
                {
                    text_notes.push(attachment);
                }
            } else {
                text_notes.push(attachment);
            }
        }

        let mut rendered_body = args.body;
        if !text_notes.is_empty() {
            rendered_body.push_str("\n\nAttachments:");
            for attachment in text_notes {
                rendered_body.push_str("\n- ");
                rendered_body.push_str(attachment.name.trim());
                if let Some(summary) = attachment
                    .summary
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    rendered_body.push_str(": ");
                    rendered_body.push_str(summary);
                }
                if let Some(reference) = attachment
                    .reference
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    rendered_body.push_str(" (");
                    rendered_body.push_str(reference);
                    rendered_body.push(')');
                }
            }
        }

        let initial_target = active_run_ctx.map_or(OutboxTarget::DefaultOwner, |run_ctx| {
            run_ctx.target().clone()
        });

        let mut request = OutboxEnqueueRequest::new(
            initial_target,
            OutboundLevel::from(args.level),
            rendered_body,
        );
        if let Some(title) = args.title {
            request = request.with_title(title);
        }
        if let Some(topic_key) = args.topic_key {
            request = request.with_topic_key(topic_key);
        }
        if let Some(workspace) = args.workspace {
            request = request.with_workspace(workspace);
        }
        if !outbound_attachments.is_empty() {
            request = request.with_attachments(outbound_attachments);
        }

        let now_ms = active_run_ctx.map_or_else(
            pi_utils::time::unix_timestamp_ms,
            RunOutboxContext::now_ms_or_wall_clock,
        );

        let record = match active_run_ctx {
            Some(run_ctx) => self
                .outbox
                .enqueue_for_run(run_ctx, request, now_ms)
                .map_err(|err| ToolError::Execution(err.to_string()))?,
            None => self
                .outbox
                .enqueue(request, now_ms)
                .map_err(|err| ToolError::Execution(err.to_string()))?,
        };

        let structured = to_raw_json(&json!({
            "deliveryId": record.delivery_id,
            "status": record.status,
            "level": record.level,
            "target": record.target,
        }))?;
        let mut result = ToolResult::text(format!(
            "Queued outbox notification {} (status: {:?}).",
            record.delivery_id, record.status
        ));
        result.structured_content = Some(structured);
        Ok(result)
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ChannelThreadContextArgs {
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default, alias = "channelId")]
    channel_id: Option<String>,
    #[serde(default, alias = "conversationId")]
    conversation_id: Option<String>,
    #[serde(default, alias = "threadId")]
    thread_id: Option<String>,
}

impl ChannelThreadContextArgs {
    fn parse(raw: &RawValue) -> Result<Self, ToolError> {
        let parsed: Self = serde_json::from_str(raw.get())
            .map_err(|error| ToolError::InvalidArguments(error.to_string()))?;
        if let Some(limit) = parsed.limit
            && !(1..=MAX_THREAD_CONTEXT_LIMIT).contains(&limit)
        {
            return Err(ToolError::InvalidArguments(format!(
                "channel_thread_context `limit` must be between 1 and {MAX_THREAD_CONTEXT_LIMIT}"
            )));
        }
        Ok(parsed)
    }
}

/// Host read-only tool `channel_thread_context` delegating thread history lookups through
/// [`ChannelPluginDriver::read_thread_context`].
#[derive(Clone)]
pub struct ChannelThreadContextTool {
    driver: Arc<ChannelPluginDriver>,
    default_thread: Option<ThreadKey>,
    lock_to_bound_thread: bool,
}

impl ChannelThreadContextTool {
    pub fn new(driver: Arc<ChannelPluginDriver>) -> Self {
        Self {
            driver,
            default_thread: None,
            lock_to_bound_thread: false,
        }
    }

    pub fn with_default_thread(mut self, thread: ThreadKey) -> Self {
        self.default_thread = Some(thread);
        self
    }

    pub fn with_locked_thread(mut self, thread: ThreadKey) -> Self {
        self.default_thread = Some(thread);
        self.lock_to_bound_thread = true;
        self
    }
}

pub fn channel_thread_context_tool(driver: Arc<ChannelPluginDriver>) -> Arc<dyn Tool> {
    Arc::new(ChannelThreadContextTool::new(driver))
}

#[async_trait]
impl Tool for ChannelThreadContextTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            output_schema: None,
            constrained_sampling: None,
            name: CHANNEL_THREAD_CONTEXT_TOOL_NAME.into(),
            label: "Channel Thread Context".into(),
            description: "Read recent messages from the active external chat thread for conversational context.".into(),
            parameters: pi_core::json::parse_raw_value(
                &serde_json::to_vec(&json!({
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "limit": {
                            "type": "integer",
                            "minimum": 1,
                            "maximum": MAX_THREAD_CONTEXT_LIMIT,
                            "description": "Maximum number of recent messages to fetch (default 20)."
                        },
                        "channel_id": {
                            "type": "string",
                            "description": "Optional channel ID override when permitted."
                        },
                        "conversation_id": {
                            "type": "string",
                            "description": "Optional conversation ID override when permitted."
                        },
                        "thread_id": {
                            "type": "string",
                            "description": "Optional thread root ID override when permitted."
                        }
                    }
                }))
                .expect("serialize channel_thread_context schema"),
            )
            .expect("parse channel_thread_context schema"),
            execution_mode: ToolExecutionMode::Parallel,
            prompt_snippet: Some(
                "Fetch recent chat messages from the external channel thread".into(),
            ),
            prompt_guidelines: Vec::new(),
        }
    }

    fn validate_arguments(&self, input: &Arc<RawValue>) -> Result<(), ToolError> {
        ChannelThreadContextArgs::parse(input).map(|_| ())
    }

    async fn execute(
        &self,
        context: ToolContext,
        _tool_call_id: ToolCallId,
        input: Arc<RawValue>,
        _updates: ToolUpdateSink,
    ) -> Result<ToolResult, ToolError> {
        context.signal().check().map_err(|_| ToolError::Aborted)?;
        let args = ChannelThreadContextArgs::parse(&input)?;
        let limit = args.limit.unwrap_or(DEFAULT_THREAD_CONTEXT_LIMIT);

        let env_run_ctx = context.env().get::<RunOutboxContext>();
        let bound_thread = env_run_ctx
            .and_then(RunOutboxContext::source_thread)
            .or(self.default_thread.as_ref());
        let must_lock = self.lock_to_bound_thread;

        let has_override =
            args.channel_id.is_some() || args.conversation_id.is_some() || args.thread_id.is_some();

        let target_thread = if has_override {
            let channel_id = args
                .channel_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or_else(|| bound_thread.map(|t| t.channel_id.as_str()))
                .ok_or_else(|| {
                    ToolError::InvalidArguments(
                        "channel_thread_context requires `channel_id` when no active thread is bound"
                            .to_owned(),
                    )
                })?
                .to_owned();
            let conversation_id = args
                .conversation_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or_else(|| bound_thread.map(|t| t.conversation_id.as_str()))
                .ok_or_else(|| {
                    ToolError::InvalidArguments(
                        "channel_thread_context requires `conversation_id` when no active thread is bound"
                            .to_owned(),
                    )
                })?
                .to_owned();
            let thread_id = match args.thread_id {
                Some(raw) => {
                    let trimmed = raw.trim();
                    (!trimmed.is_empty()).then(|| trimmed.to_owned())
                }
                None => bound_thread.and_then(|t| t.thread_id.clone()),
            };
            let requested = ThreadKey {
                channel_id,
                conversation_id,
                thread_id,
            };
            if must_lock && Some(&requested) != bound_thread {
                return Err(ToolError::Execution(
                    "channel_thread_context is restricted to the active bound thread".to_owned(),
                ));
            }
            requested
        } else {
            bound_thread.cloned().ok_or_else(|| {
                ToolError::InvalidArguments(
                    "no active channel thread in context; specify `channel_id` and `conversation_id`"
                        .to_owned(),
                )
            })?
        };

        let messages = self
            .driver
            .read_thread_context(&target_thread, limit, context.signal().clone())
            .await
            .map_err(|error| ToolError::Execution(error.to_string()))?;

        let text = if messages.is_empty() {
            format!("No recent messages found in thread {target_thread}.")
        } else {
            let mut lines = Vec::with_capacity(messages.len() + 1);
            lines.push(format!(
                "Thread context for {target_thread} ({} messages):",
                messages.len()
            ));
            for msg in &messages {
                let speaker = msg
                    .sender
                    .display_name
                    .as_deref()
                    .unwrap_or(msg.sender.external_user_id.as_str());
                lines.push(format!(
                    "- [{}] {}: {}",
                    msg.external_message_id, speaker, msg.text
                ));
            }
            lines.join("\n")
        };

        let structured = to_raw_json(&json!({
            "thread": target_thread,
            "messages": messages,
        }))?;
        let mut result = ToolResult::text(text);
        result.structured_content = Some(structured);
        Ok(result)
    }
}

pub(crate) fn to_raw_json(value: &serde_json::Value) -> Result<Arc<RawValue>, ToolError> {
    let bytes = serde_json::to_vec(value).map_err(|err| ToolError::Execution(err.to_string()))?;
    pi_core::json::parse_raw_value(&bytes).map_err(ToolError::from)
}
