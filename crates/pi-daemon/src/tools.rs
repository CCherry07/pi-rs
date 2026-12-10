use std::sync::Arc;

use async_trait::async_trait;
use pi_core::{ToolCallId, ToolExecutionMode, ToolResult, ToolSpec};
use pi_plugin::channel::{ChannelPluginDriver, OutboundLevel, ThreadKey};
use pi_plugin::{Tool, ToolContext, ToolError, ToolUpdateSink};
use serde::{Deserialize, Serialize};
use serde_json::{json, value::RawValue};

use crate::{DurableOutbox, OutboxEnqueueRequest, OutboxTarget, RunOutboxContext};

pub const OUTBOX_SEND_TOOL_NAME: &str = "outbox_send";
pub const CHANNEL_THREAD_CONTEXT_TOOL_NAME: &str = "channel_thread_context";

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
                            "items": {
                                "type": "object",
                                "additionalProperties": false,
                                "required": ["name"],
                                "properties": {
                                    "name": { "type": "string" },
                                    "summary": { "type": "string" },
                                    "reference": { "type": "string" }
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

        let mut rendered_body = args.body;
        if !args.attachments.is_empty() {
            rendered_body.push_str("\n\nAttachments:");
            for attachment in &args.attachments {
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

        let active_run_ctx = context
            .env()
            .get::<RunOutboxContext>()
            .or(self.default_run_context.as_ref());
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
}
