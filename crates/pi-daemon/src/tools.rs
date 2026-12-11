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
                if run_ctx.access_profile().is_guest_oncall() {
                    return Err(ToolError::Execution(
                        "guest oncall sessions are not permitted to send local file attachments via outbox_send"
                            .to_owned(),
                    ));
                }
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
        let must_lock = self.lock_to_bound_thread
            || env_run_ctx.is_some_and(|ctx| ctx.access_profile().is_guest_oncall());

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

fn to_raw_json(value: &serde_json::Value) -> Result<Arc<RawValue>, ToolError> {
    let bytes = serde_json::to_vec(value).map_err(|err| ToolError::Execution(err.to_string()))?;
    pi_core::json::parse_raw_value(&bytes).map_err(ToolError::from)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use pi_plugin::channel::{
        ChannelPluginDriver, ChannelPrincipal, ThreadContextMessage, ThreadKey,
    };
    use pi_plugin::{AbortHandle, Environment, Tool, ToolCallId, ToolContext, ToolUpdateSink};
    use serde_json::json;

    use super::*;
    use crate::{
        AccessProfile, DaemonStore, LocalWebhookChannelPlugin, LocalWebhookOptions, PairingService,
        PrivateDaemonDir,
    };

    #[tokio::test]
    async fn outbox_send_and_channel_thread_context_tools_roundtrip_and_isolate_guest_threads() {
        let sandbox = tempfile::tempdir().expect("create tempdir");
        let dir = PrivateDaemonDir::open(&sandbox.path().join("agent")).expect("open daemon dir");
        let store = DaemonStore::open(&dir).expect("open store");
        let pairing = PairingService::new(store.clone());
        let outbox = DurableOutbox::new(store, pairing);

        let webhook = Arc::new(
            LocalWebhookChannelPlugin::new(LocalWebhookOptions::loopback("test-secret-123"))
                .expect("build webhook plugin"),
        );
        let oncall_thread = ThreadKey::thread("local-webhook", "group-oncall", "topic-7");
        webhook.seed_thread_context(
            oncall_thread.clone(),
            vec![ThreadContextMessage {
                external_message_id: "m-1".to_owned(),
                sender: ChannelPrincipal::new("bob").with_display_name("Bob"),
                text: "Checkout service is throwing 502s since 10:12".to_owned(),
                timestamp_ms: Some(1_700_000_000_000),
            }],
        );
        let driver = Arc::new(ChannelPluginDriver::new(vec![webhook]).expect("build driver"));

        let guest_ctx = RunOutboxContext::conversational(oncall_thread.clone())
            .with_access_profile(AccessProfile::guest_oncall("svc-checkout"));
        let ctx_tool = ChannelThreadContextTool::new(Arc::clone(&driver));

        let (_abort, signal) = AbortHandle::new();
        let tool_ctx = ToolContext::standalone(signal.clone())
            .with_env(Environment::empty().with_extension(guest_ctx.clone()));
        let (updates, _rx) = ToolUpdateSink::channel();
        let ok_args =
            pi_core::json::parse_raw_value(&serde_json::to_vec(&json!({ "limit": 5 })).unwrap())
                .unwrap();
        let history_res = ctx_tool
            .execute(tool_ctx, ToolCallId::from("ctx-1"), ok_args, updates)
            .await
            .expect("read own thread context");
        assert!(!history_res.is_error);
        let rendered = format!("{:?}", history_res.content);
        assert!(rendered.contains("Checkout service is throwing 502s since 10:12"));

        // GuestOncall attempting to read a different conversation's history must be denied.
        let tool_ctx_cross = ToolContext::standalone(signal.clone())
            .with_env(Environment::empty().with_extension(guest_ctx.clone()));
        let (updates2, _rx2) = ToolUpdateSink::channel();
        let cross_args = pi_core::json::parse_raw_value(
            &serde_json::to_vec(&json!({
                "channel_id": "local-webhook",
                "conversation_id": "private-owner-dm"
            }))
            .unwrap(),
        )
        .unwrap();
        let denied = ctx_tool
            .execute(
                tool_ctx_cross,
                ToolCallId::from("ctx-2"),
                cross_args,
                updates2,
            )
            .await;
        assert!(
            denied.is_err(),
            "GuestOncall must not read thread context outside its bound thread"
        );

        // Pair owner's private DM as `default_owner_route`.
        let owner_dm = ThreadKey::new("local-webhook", "private-owner-dm");
        outbox
            .pairing()
            .bind_owner("local-webhook", "owner-alice", &owner_dm, true, 1_000)
            .expect("bind owner route");

        let send_tool = OutboxSendTool::new(outbox.clone());

        // 1. Owner background run calling `OutboxSendTool` routes to `default_owner_route` with attachments.
        let owner_ctx = RunOutboxContext::silent_unless_actionable()
            .with_workspace("svc-checkout")
            .with_now_ms(2_000);
        let (owner_updates, _owner_rx) = ToolUpdateSink::channel();
        let owner_send_args = pi_core::json::parse_raw_value(
            &serde_json::to_vec(&json!({
                "level": "urgent",
                "title": "Checkout 502 spike",
                "body": "Upstream pool exhausted.",
                "topic_key": "checkout:502",
                "attachments": [{
                    "name": "diff-summary",
                    "summary": "2 files changed",
                    "reference": "pi/fix-pool"
                }]
            }))
            .unwrap(),
        )
        .unwrap();
        let owner_res = send_tool
            .execute(
                ToolContext::standalone(signal.clone())
                    .with_env(Environment::empty().with_extension(owner_ctx.clone())),
                ToolCallId::from("send-owner-1"),
                owner_send_args,
                owner_updates,
            )
            .await
            .expect("owner outbox_send");
        assert!(!owner_res.is_error);
        assert_eq!(owner_ctx.explicit_send_count(), 1);

        // 2. GuestOncall calling `OutboxSendTool` without `workspace` clamps workspace to `"svc-checkout"`
        //    and routes strictly to `oncall_thread` (never `owner_dm`).
        let (guest_updates, _guest_rx) = ToolUpdateSink::channel();
        let guest_ok_args = pi_core::json::parse_raw_value(
            &serde_json::to_vec(&json!({
                "level": "digest",
                "body": "Investigated read-only logs for checkout."
            }))
            .unwrap(),
        )
        .unwrap();
        let guest_send_res = send_tool
            .execute(
                ToolContext::standalone(signal.clone())
                    .with_env(Environment::empty().with_extension(guest_ctx.clone())),
                ToolCallId::from("send-guest-1"),
                guest_ok_args,
                guest_updates,
            )
            .await
            .expect("guest outbox_send on own thread");
        assert!(!guest_send_res.is_error);

        let records = outbox.list_records().expect("list records");
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].target.as_ref(), Some(&owner_dm));
        assert!(records[0].body.contains("diff-summary"));
        assert_eq!(records[1].target.as_ref(), Some(&oncall_thread));
        assert_eq!(records[1].workspace.as_deref(), Some("svc-checkout"));

        // 3. GuestOncall passing a mismatched `workspace` must be rejected.
        let (guest_bad_updates, _guest_bad_rx) = ToolUpdateSink::channel();
        let guest_mismatched_ws = pi_core::json::parse_raw_value(
            &serde_json::to_vec(&json!({
                "level": "urgent",
                "body": "Spoofing another workspace ledger",
                "workspace": "private-billing-repo"
            }))
            .unwrap(),
        )
        .unwrap();
        let ws_err = send_tool
            .execute(
                ToolContext::standalone(signal)
                    .with_env(Environment::empty().with_extension(guest_ctx.clone())),
                ToolCallId::from("send-guest-bad-ws"),
                guest_mismatched_ws,
                guest_bad_updates,
            )
            .await;
        assert!(
            ws_err.is_err(),
            "GuestOncall must not spoof a mismatched workspace via outbox_send"
        );

        // 4. GuestOncall targeting `DefaultOwner` (no bound thread) or another thread via `enqueue_for_run` must be rejected.
        let unbound_guest = RunOutboxContext::silent_unless_actionable()
            .with_access_profile(AccessProfile::guest_oncall("svc-checkout"));
        assert!(
            outbox
                .enqueue_for_run(
                    &unbound_guest,
                    OutboxEnqueueRequest::to_default_owner(OutboundLevel::Urgent, "leak to owner"),
                    3_000,
                )
                .is_err(),
            "GuestOncall without bound source_thread must never route to default_owner_route"
        );
        assert!(
            outbox
                .enqueue_for_run(
                    &guest_ctx,
                    OutboxEnqueueRequest::to_default_owner(
                        OutboundLevel::Urgent,
                        "default_owner_route injection from bound guest"
                    ),
                    3_050,
                )
                .is_err(),
            "GuestOncall must not route outbox messages to DefaultOwner even when source_thread is present"
        );
        assert!(
            outbox
                .enqueue_for_run(
                    &guest_ctx,
                    OutboxEnqueueRequest::to_thread(
                        owner_dm,
                        OutboundLevel::Urgent,
                        "cross-thread injection"
                    ),
                    3_100,
                )
                .is_err(),
            "GuestOncall must not route outbox messages to another thread"
        );
    }

    #[tokio::test]
    async fn outbox_send_validates_outbound_attachment_fence_and_blocks_symlinks_and_guest_oncall()
    {
        use pi_plugin::channel::{OutboundAttachment, OutboundAttachmentKind};
        use std::io::Write;

        let sandbox = tempfile::tempdir().expect("create tempdir");
        let agent_dir = sandbox.path().join("agent");
        let dir = PrivateDaemonDir::open(&agent_dir).expect("open daemon dir");
        let store = DaemonStore::open(&dir).expect("open store");
        let pairing = PairingService::new(store.clone());
        let outbox = DurableOutbox::new(store, pairing);

        let owner_dm = ThreadKey::new("local-webhook", "owner-dm");
        outbox
            .pairing()
            .bind_owner("local-webhook", "owner-alice", &owner_dm, true, 1_000)
            .expect("bind owner route");

        let ws_root = sandbox.path().join("workspace");
        std::fs::create_dir_all(&ws_root).expect("create workspace dir");

        // Create a valid PNG inside the allowed workspace root.
        let valid_png = ws_root.join("chart.png");
        let png_bytes: &[u8] = &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 1, 2, 3, 4];
        std::fs::write(&valid_png, png_bytes).expect("write valid png");

        // Create a valid regular file inside the allowed workspace root.
        let valid_log = ws_root.join("report.txt");
        std::fs::write(&valid_log, b"all checks green\n").expect("write valid txt");

        let send_tool = OutboxSendTool::new(outbox.clone());
        let (_abort, signal) = AbortHandle::new();

        // 1. GuestOncall calling outbox_send with any attachment `path` must hard-deny with
        //    Err(ToolError::Execution(..)) and insert 0 outbox_items rows.
        let oncall_thread = ThreadKey::thread("local-webhook", "group-oncall", "topic-1");
        let guest_ctx = RunOutboxContext::conversational(oncall_thread)
            .with_access_profile(AccessProfile::guest_oncall("svc-checkout"))
            .with_allowed_attachment_roots(vec![ws_root.clone()])
            .with_agent_dir(agent_dir.clone())
            .with_now_ms(2_000);
        let (guest_updates, _guest_rx) = ToolUpdateSink::channel();
        let guest_args = pi_core::json::parse_raw_value(
            &serde_json::to_vec(&json!({
                "level": "digest",
                "body": "Trying to attach workspace screenshot from guest session",
                "attachments": [{
                    "name": "a.png",
                    "path": valid_png.to_string_lossy()
                }]
            }))
            .unwrap(),
        )
        .unwrap();
        let guest_err = send_tool
            .execute(
                ToolContext::standalone(signal.clone())
                    .with_env(Environment::empty().with_extension(guest_ctx)),
                ToolCallId::from("guest-attach-1"),
                guest_args,
                guest_updates,
            )
            .await
            .expect_err("GuestOncall must not send file attachments");
        assert!(
            matches!(guest_err, ToolError::Execution(_)),
            "expected ToolError::Execution for GuestOncall attachment denial, got: {guest_err:?}"
        );
        assert_eq!(
            outbox.list_records().expect("list records").len(),
            0,
            "denied GuestOncall send must insert 0 outbox_items rows"
        );

        // 2. Owner passing symlink escapes, sensitive files, empty file, oversized image/file,
        //    or 9 attachments must all fail closed with 0 outbox_items rows inserted.
        let owner_ctx = RunOutboxContext::conversational(owner_dm.clone())
            .with_allowed_attachment_roots(vec![ws_root.clone()])
            .with_agent_dir(agent_dir.clone())
            .with_now_ms(2_100);

        let outside_dir = sandbox.path().join("outside");
        let fake_ssh = outside_dir.join(".ssh");
        std::fs::create_dir_all(&fake_ssh).expect("create fake .ssh");
        let ssh_key = fake_ssh.join("id_rsa");
        std::fs::write(&ssh_key, b"PRIVATE KEY MATERIAL").expect("write fake id_rsa");

        let fake_aws = outside_dir.join(".aws");
        std::fs::create_dir_all(&fake_aws).expect("create fake .aws");
        let aws_creds = fake_aws.join("credentials");
        std::fs::write(&aws_creds, b"[default]\naws_secret_access_key=xxx").expect("write aws");

        let channels_json = agent_dir.join("channels.json");
        std::fs::write(&channels_json, b"{\"secret\":\"x\"}").expect("write channels.json");
        let auth_json = agent_dir.join("auth.json");
        std::fs::write(&auth_json, b"{\"token\":\"y\"}").expect("write auth.json");
        let mcp_auth_json = agent_dir.join("mcp-auth.json");
        std::fs::write(&mcp_auth_json, b"{\"token\":\"z\"}").expect("write mcp-auth.json");
        let state_db = dir.state_db_path();

        let ws_dotenv = ws_root.join(".env");
        std::fs::write(&ws_dotenv, b"API_KEY=secret").expect("write .env");
        let ws_dotenv_prod = ws_root.join(".env.production");
        std::fs::write(&ws_dotenv_prod, b"API_KEY=prod-secret").expect("write .env.production");

        let outside_plain = outside_dir.join("notes.txt");
        std::fs::write(&outside_plain, b"outside root file").expect("write outside file");

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink(&ssh_key, ws_root.join("link_ssh.txt")).expect("symlink ssh");
            symlink(&aws_creds, ws_root.join("link_aws.txt")).expect("symlink aws");
            symlink(&channels_json, ws_root.join("link_channels.txt")).expect("symlink channels");
            symlink(&auth_json, ws_root.join("link_auth.txt")).expect("symlink auth");
            symlink(&mcp_auth_json, ws_root.join("link_mcp_auth.txt")).expect("symlink mcp-auth");
            symlink(&state_db, ws_root.join("link_state_db.txt")).expect("symlink state.db");
            symlink(&outside_plain, ws_root.join("link_outside.txt")).expect("symlink outside");
        }

        let empty_file = ws_root.join("empty.png");
        std::fs::write(&empty_file, b"").expect("write empty file");

        let huge_image = ws_root.join("huge.png");
        {
            let mut f = std::fs::File::create(&huge_image).expect("create huge png");
            f.write_all(png_bytes).expect("write png header");
            f.set_len(MAX_OUTBOUND_IMAGE_BYTES + 1)
                .expect("extend huge png past 10 MiB");
        }

        let huge_file = ws_root.join("huge.bin");
        {
            let mut f = std::fs::File::create(&huge_file).expect("create huge bin");
            f.write_all(b"DATA").expect("write bin header");
            f.set_len(MAX_OUTBOUND_FILE_BYTES + 1)
                .expect("extend huge file past 30 MiB");
        }

        let mut blocked_paths = vec![
            ws_root.clone(),
            ws_dotenv.clone(),
            ws_dotenv_prod.clone(),
            empty_file.clone(),
            huge_image.clone(),
            huge_file.clone(),
            outside_plain.clone(),
            channels_json.clone(),
            auth_json.clone(),
            mcp_auth_json.clone(),
            state_db.clone(),
        ];
        #[cfg(unix)]
        blocked_paths.extend([
            ws_root.join("link_ssh.txt"),
            ws_root.join("link_aws.txt"),
            ws_root.join("link_channels.txt"),
            ws_root.join("link_auth.txt"),
            ws_root.join("link_mcp_auth.txt"),
            ws_root.join("link_state_db.txt"),
            ws_root.join("link_outside.txt"),
        ]);

        for (idx, blocked_path) in blocked_paths.iter().enumerate() {
            let (u, _rx) = ToolUpdateSink::channel();
            let args = pi_core::json::parse_raw_value(
                &serde_json::to_vec(&json!({
                    "level": "urgent",
                    "body": "Attempting blocked attachment",
                    "attachments": [{
                        "name": format!("blocked-{idx}"),
                        "path": blocked_path.to_string_lossy()
                    }]
                }))
                .unwrap(),
            )
            .unwrap();
            let res = send_tool
                .execute(
                    ToolContext::standalone(signal.clone())
                        .with_env(Environment::empty().with_extension(owner_ctx.clone())),
                    ToolCallId::from(format!("owner-blocked-{idx}")),
                    args,
                    u,
                )
                .await;
            assert!(
                res.is_err(),
                "expected blocked attachment {} to fail closed",
                blocked_path.display()
            );
        }

        // 9 attachments (> MAX_OUTBOUND_ATTACHMENTS = 8) must fail closed.
        let nine_attachments: Vec<serde_json::Value> = (0..9)
            .map(|i| {
                json!({
                    "name": format!("chart-{i}.png"),
                    "path": valid_png.to_string_lossy()
                })
            })
            .collect();
        let (u9, _rx9) = ToolUpdateSink::channel();
        let nine_args = pi_core::json::parse_raw_value(
            &serde_json::to_vec(&json!({
                "level": "digest",
                "body": "Too many attachments",
                "attachments": nine_attachments
            }))
            .unwrap(),
        )
        .unwrap();
        let nine_res = send_tool
            .execute(
                ToolContext::standalone(signal.clone())
                    .with_env(Environment::empty().with_extension(owner_ctx.clone())),
                ToolCallId::from("owner-nine"),
                nine_args,
                u9,
            )
            .await;
        assert!(
            nine_res.is_err(),
            "9 attachments must be rejected (max {MAX_OUTBOUND_ATTACHMENTS})"
        );

        assert_eq!(
            outbox.list_records().expect("list records").len(),
            0,
            "all rejected owner sends must leave 0 outbox_items rows"
        );

        // Also verify explicit sensitive denylist works even when agent_dir is None and
        // sensitive filenames appear inside an allowed root.
        let ws_auth = ws_root.join("auth.json");
        std::fs::write(&ws_auth, b"{}").expect("write ws auth.json");
        let ws_mcp_auth = ws_root.join("mcp-auth.json");
        std::fs::write(&ws_mcp_auth, b"{}").expect("write ws mcp-auth.json");
        let ws_channels = ws_root.join("channels.json");
        std::fs::write(&ws_channels, b"{}").expect("write ws channels.json");
        let ws_daemon_dir = ws_root.join("daemon");
        std::fs::create_dir_all(&ws_daemon_dir).expect("create ws daemon dir");
        let ws_state_db = ws_daemon_dir.join("state.db");
        std::fs::write(&ws_state_db, b"sqlite").expect("write ws daemon/state.db");
        for sensitive in [&ws_auth, &ws_mcp_auth, &ws_channels, &ws_state_db] {
            assert!(
                validate_outbound_attachment_path(
                    sensitive.to_str().unwrap(),
                    "secret",
                    std::slice::from_ref(&ws_root),
                    None,
                )
                .is_err(),
                "sensitive path {} must be denied even with agent_dir = None",
                sensitive.display()
            );
        }

        // Verify 15 MiB non-image file succeeds (<= 30 MiB) while 11 MiB PNG renamed to `.bin`
        // still fails the 10 MiB image cap via magic-header sniffing, and `<agent_dir>/daemon/attachments`
        // is allowed when explicitly rooted.
        let medium_file = ws_root.join("archive.bin");
        {
            let mut f = std::fs::File::create(&medium_file).expect("create medium bin");
            f.write_all(b"ARCHIVE").expect("write header");
            f.set_len(15 * 1024 * 1024).expect("set 15 MiB length");
        }
        let validated_medium = validate_outbound_attachment_path(
            medium_file.to_str().unwrap(),
            "archive.bin",
            std::slice::from_ref(&ws_root),
            Some(&agent_dir),
        )
        .expect("15 MiB regular file must pass 30 MiB file cap");
        assert_eq!(validated_medium.kind, OutboundAttachmentKind::File);

        let disguised_png = ws_root.join("disguised.bin");
        {
            let mut f = std::fs::File::create(&disguised_png).expect("create disguised png");
            f.write_all(png_bytes).expect("write png magic");
            f.set_len(MAX_OUTBOUND_IMAGE_BYTES + 1)
                .expect("extend past 10 MiB");
        }
        assert!(
            validate_outbound_attachment_path(
                disguised_png.to_str().unwrap(),
                "disguised.bin",
                std::slice::from_ref(&ws_root),
                Some(&agent_dir),
            )
            .is_err(),
            "PNG magic bytes must enforce the 10 MiB image cap regardless of extension"
        );

        let staged_dir = agent_dir.join("daemon").join("attachments").join("ch1");
        std::fs::create_dir_all(&staged_dir).expect("create staged attachments dir");
        let staged_png = staged_dir.join("in.png");
        std::fs::write(&staged_png, png_bytes).expect("write staged png");
        let validated_staged = validate_outbound_attachment_path(
            staged_png.to_str().unwrap(),
            "in.png",
            &[agent_dir.join("daemon").join("attachments")],
            Some(&agent_dir),
        )
        .expect("staged file under <agent_dir>/daemon/attachments must be permitted");
        assert_eq!(validated_staged.kind, OutboundAttachmentKind::Image);

        // Verify Owner with no configured allowed_attachment_roots fails closed.
        let no_roots_ctx = RunOutboxContext::conversational(owner_dm.clone()).with_now_ms(2_150);
        assert!(
            outbox
                .enqueue_for_run(
                    &no_roots_ctx,
                    OutboxEnqueueRequest::to_thread(
                        owner_dm.clone(),
                        OutboundLevel::Urgent,
                        "no roots",
                    )
                    .with_attachments(vec![OutboundAttachment {
                        name: "chart.png".to_owned(),
                        path: valid_png.to_string_lossy().into_owned(),
                        mime_type: Some("image/png".to_owned()),
                        kind: OutboundAttachmentKind::Image,
                    }]),
                    2_150,
                )
                .is_err(),
            "Owner with empty allowed_attachment_roots must fail closed"
        );

        // Verify GuestOncall calling enqueue_for_run directly with attachments also fails closed.
        let direct_guest_ctx =
            RunOutboxContext::conversational(ThreadKey::thread("local-webhook", "g", "t"))
                .with_access_profile(AccessProfile::guest_oncall("svc-checkout"))
                .with_allowed_attachment_roots(vec![ws_root.clone()]);
        assert!(
            outbox
                .enqueue_for_run(
                    &direct_guest_ctx,
                    OutboxEnqueueRequest::to_thread(
                        ThreadKey::thread("local-webhook", "g", "t"),
                        OutboundLevel::Digest,
                        "direct guest attach",
                    )
                    .with_attachments(vec![OutboundAttachment {
                        name: "chart.png".to_owned(),
                        path: valid_png.to_string_lossy().into_owned(),
                        mime_type: Some("image/png".to_owned()),
                        kind: OutboundAttachmentKind::Image,
                    }]),
                    2_160,
                )
                .is_err(),
            "GuestOncall calling enqueue_for_run directly with attachments must fail closed"
        );

        // 3. Owner sending a valid PNG + valid text file inside allowed roots succeeds,
        //    persists canonical OutboundAttachment entries, and OutboxRecord::to_outbound_delivery carries them.
        let (ok_u, _ok_rx) = ToolUpdateSink::channel();
        let ok_args = pi_core::json::parse_raw_value(
            &serde_json::to_vec(&json!({
                "level": "urgent",
                "title": "Latency chart",
                "body": "Attached chart and diagnostic log.",
                "attachments": [
                    { "name": "chart.png", "path": valid_png.to_string_lossy() },
                    { "name": "report.txt", "path": valid_log.to_string_lossy() }
                ]
            }))
            .unwrap(),
        )
        .unwrap();
        let ok_res = send_tool
            .execute(
                ToolContext::standalone(signal)
                    .with_env(Environment::empty().with_extension(owner_ctx)),
                ToolCallId::from("owner-valid-attach"),
                ok_args,
                ok_u,
            )
            .await
            .expect("valid owner attachment send must succeed");
        assert!(!ok_res.is_error);

        let records = outbox.list_records().expect("list persisted records");
        assert_eq!(records.len(), 1);
        let canonical_png = std::fs::canonicalize(&valid_png)
            .expect("canonical png")
            .to_string_lossy()
            .into_owned();
        let canonical_log = std::fs::canonicalize(&valid_log)
            .expect("canonical txt")
            .to_string_lossy()
            .into_owned();
        let expected_attachments = vec![
            OutboundAttachment {
                name: "chart.png".to_owned(),
                path: canonical_png,
                mime_type: Some("image/png".to_owned()),
                kind: OutboundAttachmentKind::Image,
            },
            OutboundAttachment {
                name: "report.txt".to_owned(),
                path: canonical_log,
                mime_type: Some("text/plain".to_owned()),
                kind: OutboundAttachmentKind::File,
            },
        ];
        assert_eq!(records[0].attachments, expected_attachments);
        let delivery = records[0]
            .to_outbound_delivery()
            .expect("to_outbound_delivery");
        assert_eq!(delivery.attachments, expected_attachments);
    }
}
