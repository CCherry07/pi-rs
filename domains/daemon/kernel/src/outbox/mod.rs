pub mod dispatcher;
pub mod quiet_hours;
#[cfg(test)]
mod tests;
pub mod tools;

pub use crate::memory::reported::{
    MAX_RECENT_NOTIFICATIONS_PROMPT_BYTES, NOTIFICATION_LEDGER_WINDOW_MS, TaskCheckpoint,
};
pub use dispatcher::{DispatchReport, OutboxDispatcher, OutboxRetryPolicy};
pub use quiet_hours::QuietHoursConfig;
pub use tools::{
    CHANNEL_THREAD_CONTEXT_TOOL_NAME, ChannelThreadContextTool, MAX_OUTBOUND_ATTACHMENTS,
    MAX_OUTBOUND_FILE_BYTES, MAX_OUTBOUND_IMAGE_BYTES, OUTBOX_SEND_TOOL_NAME, OutboxAttachmentRef,
    OutboxSendTool, channel_thread_context_tool, outbox_send_tool,
    validate_outbound_attachment_path,
};

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use pi_plugin::channel::{
    ChannelPluginDriver, InboundEnvelope, InboundKind, OutboundActionButton, OutboundAttachment,
    OutboundDelivery, OutboundLevel, ReplyPolicy, ThreadKey,
};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::inbox::pairing::require_non_empty;
use crate::memory::reported::{
    self, insert_notification_log_in_tx, should_record_in_notification_ledger,
};
use crate::storage::classify_sqlite_error;
use crate::{AccessProfile, DaemonError, DaemonStore, InboxClaim, PairingService};
use quiet_hours::{quiet_hours_in_conn, set_quiet_hours_in_tx};

const DEFAULT_OWNER_ROUTE_META_KEY: &str = "default_owner_route";

/// Destination specification for an Outbox item before pairing resolution.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum OutboxTarget {
    /// Resolve via `PairingService::default_owner_route()`, settling to `LocalRetained` if unpaired.
    #[default]
    DefaultOwner,
    /// Route explicitly to `thread`.
    Thread { thread: ThreadKey },
}

impl OutboxTarget {
    pub fn thread(thread: ThreadKey) -> Self {
        Self::Thread { thread }
    }
}

/// Lifecycle state of a persisted [`OutboxRecord`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum OutboxStatus {
    Pending,
    HeldForQuietHours,
    Delivered,
    Merged,
    LocalRetained,
    DeadLetter,
}

impl OutboxStatus {
    pub(crate) fn as_sql(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::HeldForQuietHours => "held_for_quiet_hours",
            Self::Delivered => "delivered",
            Self::Merged => "merged",
            Self::LocalRetained => "local_retained",
            Self::DeadLetter => "dead_letter",
        }
    }

    pub(crate) fn from_sql(raw: &str) -> Result<Self, DaemonError> {
        match raw {
            "pending" => Ok(Self::Pending),
            "held_for_quiet_hours" => Ok(Self::HeldForQuietHours),
            "delivered" => Ok(Self::Delivered),
            "merged" => Ok(Self::Merged),
            "local_retained" => Ok(Self::LocalRetained),
            "dead_letter" => Ok(Self::DeadLetter),
            other => Err(DaemonError::FatalStorage(format!(
                "unknown outbox_items.status value: {other}"
            ))),
        }
    }
}

/// Persisted Outbox entry stored in `outbox_items`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OutboxRecord {
    pub delivery_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<ThreadKey>,
    pub level: OutboundLevel,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub body: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to_message_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub actions: Vec<OutboundActionButton>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<OutboundAttachment>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topic_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    pub status: OutboxStatus,
    pub attempt_count: u32,
    pub next_attempt_at_ms: i64,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivered_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_message_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merged_into_delivery_id: Option<String>,
}

impl OutboxRecord {
    pub fn to_outbound_delivery(&self) -> Option<OutboundDelivery> {
        let target = self.target.clone()?;
        Some(OutboundDelivery {
            delivery_id: self.delivery_id.clone(),
            target,
            level: self.level,
            title: self.title.clone(),
            body: self.body.clone(),
            reply_to_message_id: self.reply_to_message_id.clone(),
            approval_id: self.approval_id.clone(),
            actions: self.actions.clone(),
            attachments: self.attachments.clone(),
            topic_key: self.topic_key.clone(),
            workspace: self.workspace.clone(),
        })
    }
}

/// Request payload passed to [`DurableOutbox::enqueue`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OutboxEnqueueRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_id: Option<String>,
    #[serde(default)]
    pub target: OutboxTarget,
    pub level: OutboundLevel,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub body: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to_message_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub actions: Vec<OutboundActionButton>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<OutboundAttachment>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topic_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
}

impl OutboxEnqueueRequest {
    pub fn new(target: OutboxTarget, level: OutboundLevel, body: impl Into<String>) -> Self {
        Self {
            delivery_id: None,
            target,
            level,
            title: None,
            body: body.into(),
            reply_to_message_id: None,
            approval_id: None,
            actions: Vec::new(),
            attachments: Vec::new(),
            topic_key: None,
            workspace: None,
        }
    }

    pub fn to_default_owner(level: OutboundLevel, body: impl Into<String>) -> Self {
        Self::new(OutboxTarget::DefaultOwner, level, body)
    }

    pub fn to_thread(thread: ThreadKey, level: OutboundLevel, body: impl Into<String>) -> Self {
        Self::new(OutboxTarget::thread(thread), level, body)
    }

    pub fn with_delivery_id(mut self, delivery_id: impl Into<String>) -> Self {
        self.delivery_id = Some(delivery_id.into());
        self
    }

    pub fn with_title(mut self, title: impl Into<String>) -> Self {
        self.title = Some(title.into());
        self
    }

    pub fn with_reply_to_message_id(mut self, message_id: impl Into<String>) -> Self {
        self.reply_to_message_id = Some(message_id.into());
        self
    }

    pub fn with_approval_id(mut self, approval_id: impl Into<String>) -> Self {
        self.approval_id = Some(approval_id.into());
        self
    }

    pub fn with_actions(mut self, actions: Vec<OutboundActionButton>) -> Self {
        self.actions = actions;
        self
    }

    pub fn with_attachments(mut self, attachments: Vec<OutboundAttachment>) -> Self {
        self.attachments = attachments;
        self
    }

    pub fn with_topic_key(mut self, topic_key: impl Into<String>) -> Self {
        self.topic_key = Some(topic_key.into());
        self
    }

    pub fn with_workspace(mut self, workspace: impl Into<String>) -> Self {
        self.workspace = Some(workspace.into());
        self
    }
}

impl From<OutboundDelivery> for OutboxEnqueueRequest {
    fn from(delivery: OutboundDelivery) -> Self {
        let delivery_id = (!delivery.delivery_id.trim().is_empty()).then_some(delivery.delivery_id);
        Self {
            delivery_id,
            target: OutboxTarget::thread(delivery.target),
            level: delivery.level,
            title: delivery.title,
            body: delivery.body,
            reply_to_message_id: delivery.reply_to_message_id,
            approval_id: delivery.approval_id,
            actions: delivery.actions,
            attachments: delivery.attachments,
            topic_key: delivery.topic_key,
            workspace: delivery.workspace,
        }
    }
}

/// Per-run Outbox routing & Silent Run tracking context shared between [`crate::OutboxSendTool`]
/// and [`DurableOutbox::finalize_run_output`].
#[derive(Debug, Clone)]
pub struct RunOutboxContext {
    run_id: String,
    reply_policy: ReplyPolicy,
    target: OutboxTarget,
    source_thread: Option<ThreadKey>,
    access_profile: AccessProfile,
    workspace: Option<String>,
    reply_to_message_id: Option<String>,
    allowed_attachment_roots: Vec<PathBuf>,
    agent_dir: Option<PathBuf>,
    active_cwd: Option<PathBuf>,
    now_ms_override: Option<i64>,
    explicit_sends: Arc<AtomicUsize>,
}

impl RunOutboxContext {
    pub fn conversational(thread: ThreadKey) -> Self {
        Self {
            run_id: Uuid::now_v7().to_string(),
            reply_policy: ReplyPolicy::Conversational,
            target: OutboxTarget::thread(thread.clone()),
            source_thread: Some(thread),
            access_profile: AccessProfile::owner(),
            workspace: None,
            reply_to_message_id: None,
            allowed_attachment_roots: Vec::new(),
            agent_dir: None,
            active_cwd: None,
            now_ms_override: None,
            explicit_sends: Arc::new(AtomicUsize::new(0)),
        }
    }

    pub fn silent_unless_actionable() -> Self {
        Self {
            run_id: Uuid::now_v7().to_string(),
            reply_policy: ReplyPolicy::SilentUnlessActionable,
            target: OutboxTarget::DefaultOwner,
            source_thread: None,
            access_profile: AccessProfile::owner(),
            workspace: None,
            reply_to_message_id: None,
            allowed_attachment_roots: Vec::new(),
            agent_dir: None,
            active_cwd: None,
            now_ms_override: None,
            explicit_sends: Arc::new(AtomicUsize::new(0)),
        }
    }

    pub fn for_inbound(envelope: &InboundEnvelope) -> Self {
        let reply_policy = envelope.kind.reply_policy();
        let target = match &envelope.kind {
            InboundKind::Prompt { .. } | InboundKind::ApprovalDecision { .. } => {
                OutboxTarget::thread(envelope.thread.clone())
            }
            InboundKind::Alert { .. }
            | InboundKind::TimerWake { .. }
            | InboundKind::Control { .. } => OutboxTarget::DefaultOwner,
        };
        let is_background_wake = matches!(
            envelope.kind,
            InboundKind::Alert { .. } | InboundKind::TimerWake { .. }
        );
        Self {
            run_id: Uuid::now_v7().to_string(),
            reply_policy,
            target,
            source_thread: Some(envelope.thread.clone()),
            access_profile: AccessProfile::owner().with_background_wake(is_background_wake),
            workspace: envelope.kind.workspace_hint().map(str::to_owned),
            reply_to_message_id: envelope.external_message_id.clone(),
            allowed_attachment_roots: Vec::new(),
            agent_dir: None,
            active_cwd: None,
            now_ms_override: None,
            explicit_sends: Arc::new(AtomicUsize::new(0)),
        }
    }

    pub fn from_claim(claim: &InboxClaim) -> Self {
        let conversational = claim
            .envelopes
            .iter()
            .any(|env| env.kind.reply_policy() == ReplyPolicy::Conversational);
        let direct_thread_reply = claim.envelopes.iter().any(|env| {
            matches!(
                env.kind,
                InboundKind::Prompt { .. } | InboundKind::ApprovalDecision { .. }
            )
        });
        let workspace = claim
            .envelopes
            .iter()
            .rev()
            .find_map(|env| env.kind.workspace_hint().map(str::to_owned));
        let reply_to_message_id = claim
            .envelopes
            .iter()
            .rev()
            .find_map(|env| env.external_message_id.clone());

        let is_background_wake = !claim.envelopes.is_empty()
            && claim.envelopes.iter().all(|env| {
                matches!(
                    env.kind,
                    InboundKind::TimerWake { .. } | InboundKind::Alert { .. }
                )
            });

        Self {
            run_id: claim.claim_id.clone(),
            reply_policy: if conversational {
                ReplyPolicy::Conversational
            } else {
                ReplyPolicy::SilentUnlessActionable
            },
            target: if direct_thread_reply {
                OutboxTarget::thread(claim.thread.clone())
            } else {
                OutboxTarget::DefaultOwner
            },
            source_thread: Some(claim.thread.clone()),
            access_profile: claim
                .access_profile
                .clone()
                .with_background_wake(is_background_wake),
            workspace,
            reply_to_message_id,
            allowed_attachment_roots: Vec::new(),
            agent_dir: None,
            active_cwd: None,
            now_ms_override: None,
            explicit_sends: Arc::new(AtomicUsize::new(0)),
        }
    }

    pub fn with_target(mut self, target: OutboxTarget) -> Self {
        self.target = target;
        self
    }

    pub fn with_thread_target(mut self, thread: ThreadKey) -> Self {
        self.target = OutboxTarget::thread(thread);
        self
    }

    pub fn with_source_thread(mut self, thread: ThreadKey) -> Self {
        self.source_thread = Some(thread);
        self
    }

    pub fn with_access_profile(mut self, access_profile: AccessProfile) -> Self {
        self.access_profile = access_profile;
        self
    }

    pub fn with_workspace(mut self, workspace: impl Into<String>) -> Self {
        self.workspace = Some(workspace.into());
        self
    }

    pub fn with_reply_to_message_id(mut self, message_id: impl Into<String>) -> Self {
        self.reply_to_message_id = Some(message_id.into());
        self
    }

    pub fn with_allowed_attachment_roots(mut self, roots: Vec<PathBuf>) -> Self {
        self.allowed_attachment_roots = roots;
        self
    }

    pub fn with_agent_dir(mut self, agent_dir: impl Into<PathBuf>) -> Self {
        self.agent_dir = Some(agent_dir.into());
        self
    }

    pub fn with_active_cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.active_cwd = Some(cwd.into());
        self
    }

    pub fn with_now_ms(mut self, now_ms: i64) -> Self {
        self.now_ms_override = Some(now_ms);
        self
    }

    pub fn now_ms_or_wall_clock(&self) -> i64 {
        self.now_ms_override
            .unwrap_or_else(pi_utils::time::unix_timestamp_ms)
    }

    pub fn run_id(&self) -> &str {
        &self.run_id
    }

    pub fn reply_policy(&self) -> ReplyPolicy {
        self.reply_policy
    }

    pub fn target(&self) -> &OutboxTarget {
        &self.target
    }

    pub fn source_thread(&self) -> Option<&ThreadKey> {
        self.source_thread.as_ref()
    }

    pub fn access_profile(&self) -> &AccessProfile {
        &self.access_profile
    }

    pub fn workspace(&self) -> Option<&str> {
        self.workspace.as_deref()
    }

    pub fn reply_to_message_id(&self) -> Option<&str> {
        self.reply_to_message_id.as_deref()
    }

    pub fn allowed_attachment_roots(&self) -> &[PathBuf] {
        &self.allowed_attachment_roots
    }

    pub fn agent_dir(&self) -> Option<&Path> {
        self.agent_dir.as_deref()
    }

    pub fn active_cwd(&self) -> Option<&Path> {
        self.active_cwd.as_deref()
    }

    pub fn record_explicit_send(&self) {
        self.explicit_sends.fetch_add(1, Ordering::SeqCst);
    }

    pub fn explicit_send_count(&self) -> usize {
        self.explicit_sends.load(Ordering::SeqCst)
    }
}

/// Outcome returned by [`DurableOutbox::finalize_run_output`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "outcome",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum FinalizeRunOutcome {
    SilentRun,
    AlreadySent { explicit_count: usize },
    AutoReplied { record: Box<OutboxRecord> },
}

/// SQLite-backed durable Outbox enforcing Silent Runs, Quiet Hours digest holding/merging,
/// `LocalRetained` fallback when unpaired, and 48-hour anti-nag prompt summaries.
#[derive(Debug, Clone)]
pub struct DurableOutbox {
    store: DaemonStore,
    pairing: PairingService,
}

impl DurableOutbox {
    pub fn new(store: DaemonStore, pairing: PairingService) -> Self {
        Self { store, pairing }
    }

    pub fn store(&self) -> &DaemonStore {
        &self.store
    }

    pub fn pairing(&self) -> &PairingService {
        &self.pairing
    }

    pub fn set_quiet_hours(
        &self,
        config: QuietHoursConfig,
        now_ms: i64,
    ) -> Result<(), DaemonError> {
        self.store
            .with_immediate_tx(|tx| set_quiet_hours_in_tx(tx, &config, now_ms))
    }

    pub fn quiet_hours(&self) -> Result<QuietHoursConfig, DaemonError> {
        self.store.with_conn(|conn| quiet_hours_in_conn(conn))
    }

    pub fn enqueue(
        &self,
        request: impl Into<OutboxEnqueueRequest>,
        now_ms: i64,
    ) -> Result<OutboxRecord, DaemonError> {
        let req = request.into();
        require_non_empty(&req.body, "outbox.body")?;
        if req.attachments.len() > MAX_OUTBOUND_ATTACHMENTS {
            return Err(DaemonError::InvalidInput(format!(
                "outbox delivery accepts at most {MAX_OUTBOUND_ATTACHMENTS} attachments (got {})",
                req.attachments.len()
            )));
        }

        let delivery_id =
            clean_opt_string(req.delivery_id).unwrap_or_else(|| Uuid::now_v7().to_string());
        let title = clean_opt_string(req.title);
        let reply_to_message_id = clean_opt_string(req.reply_to_message_id);
        let approval_id = clean_opt_string(req.approval_id);
        let topic_key = clean_opt_string(req.topic_key);
        let workspace = clean_opt_string(req.workspace);
        let level = req.level;
        let body = req.body;
        let actions = req.actions;
        let attachments = req.attachments;

        let explicit_thread = match req.target {
            OutboxTarget::DefaultOwner => None,
            OutboxTarget::Thread { mut thread } => {
                thread.channel_id =
                    require_non_empty(&thread.channel_id, "target.channel_id")?.to_owned();
                thread.conversation_id =
                    require_non_empty(&thread.conversation_id, "target.conversation_id")?
                        .to_owned();
                thread.thread_id = clean_opt_string(thread.thread_id);
                Some(thread)
            }
        };

        self.store.with_immediate_tx(|tx| {
            let target = match explicit_thread {
                Some(thread) => Some(thread),
                None => default_owner_route_in_conn(tx)?,
            };

            let (status, next_attempt_at_ms) = if target.is_none() {
                (OutboxStatus::LocalRetained, now_ms)
            } else if !level.bypasses_quiet_hours() {
                let quiet = quiet_hours_in_conn(tx)?;
                if let Some(window_end_ms) = quiet.active_window_end_ms(now_ms)? {
                    (OutboxStatus::HeldForQuietHours, window_end_ms)
                } else {
                    (OutboxStatus::Pending, now_ms)
                }
            } else {
                (OutboxStatus::Pending, now_ms)
            };

            let record = OutboxRecord {
                delivery_id,
                target,
                level,
                title,
                body,
                reply_to_message_id,
                approval_id,
                actions,
                attachments,
                topic_key,
                workspace,
                status,
                attempt_count: 0,
                next_attempt_at_ms,
                created_at_ms: now_ms,
                updated_at_ms: now_ms,
                delivered_at_ms: None,
                external_message_id: None,
                last_error: None,
                merged_into_delivery_id: None,
            };

            insert_outbox_record_in_tx(tx, &record)?;
            if should_record_in_notification_ledger(&record) {
                insert_notification_log_in_tx(tx, &record, now_ms)?;
            }
            Ok(record)
        })
    }

    pub fn enqueue_for_run(
        &self,
        run_ctx: &RunOutboxContext,
        mut request: OutboxEnqueueRequest,
        now_ms: i64,
    ) -> Result<OutboxRecord, DaemonError> {
        enforce_and_populate_run_context(run_ctx, &mut request)?;
        let record = self.enqueue(request, now_ms)?;
        run_ctx.record_explicit_send();
        Ok(record)
    }

    pub fn finalize_run_output(
        &self,
        run_ctx: &RunOutboxContext,
        final_assistant_text: Option<&str>,
        now_ms: i64,
    ) -> Result<FinalizeRunOutcome, DaemonError> {
        let explicit_count = run_ctx.explicit_send_count();
        if explicit_count > 0 {
            return Ok(FinalizeRunOutcome::AlreadySent { explicit_count });
        }

        match run_ctx.reply_policy() {
            ReplyPolicy::SilentUnlessActionable => Ok(FinalizeRunOutcome::SilentRun),
            ReplyPolicy::Conversational => {
                let Some(body) = final_assistant_text.filter(|text| !text.trim().is_empty()) else {
                    return Ok(FinalizeRunOutcome::SilentRun);
                };
                let mut req = OutboxEnqueueRequest::new(
                    run_ctx.target().clone(),
                    OutboundLevel::DirectReply,
                    body,
                );
                enforce_and_populate_run_context(run_ctx, &mut req)?;
                let record = self.enqueue(req, now_ms)?;
                Ok(FinalizeRunOutcome::AutoReplied {
                    record: Box::new(record),
                })
            }
        }
    }

    pub async fn dispatch_due(
        &self,
        driver: &ChannelPluginDriver,
        now_ms: i64,
    ) -> Result<DispatchReport, DaemonError> {
        OutboxDispatcher::new(self.clone())
            .dispatch_due(driver, now_ms)
            .await
    }

    pub fn get_record(&self, delivery_id: &str) -> Result<Option<OutboxRecord>, DaemonError> {
        let trimmed = delivery_id.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        self.store.with_conn(|conn| {
            let mut stmt = conn
                .prepare(&format!(
                    "SELECT {OUTBOX_SELECT_COLUMNS}
                     FROM outbox_items
                     WHERE delivery_id = ?1"
                ))
                .map_err(classify_sqlite_error)?;
            let mut rows = stmt
                .query(params![trimmed])
                .map_err(classify_sqlite_error)?;
            match rows.next().map_err(classify_sqlite_error)? {
                Some(row) => decode_outbox_row(row).map(Some),
                None => Ok(None),
            }
        })
    }

    pub fn list_records(&self) -> Result<Vec<OutboxRecord>, DaemonError> {
        self.store.with_conn(|conn| {
            let mut stmt = conn
                .prepare(&format!(
                    "SELECT {OUTBOX_SELECT_COLUMNS}
                     FROM outbox_items
                     ORDER BY seq ASC"
                ))
                .map_err(classify_sqlite_error)?;
            let mut rows = stmt.query([]).map_err(classify_sqlite_error)?;
            let mut out = Vec::new();
            while let Some(row) = rows.next().map_err(classify_sqlite_error)? {
                out.push(decode_outbox_row(row)?);
            }
            Ok(out)
        })
    }

    pub fn status_counts(&self) -> Result<crate::OutboxStatusCounts, DaemonError> {
        self.store.with_conn(|conn| {
            let mut stmt = conn
                .prepare("SELECT status, COUNT(*) FROM outbox_items GROUP BY status")
                .map_err(classify_sqlite_error)?;
            let mut rows = stmt.query([]).map_err(classify_sqlite_error)?;
            let mut counts = crate::OutboxStatusCounts::default();
            while let Some(row) = rows.next().map_err(classify_sqlite_error)? {
                let raw_status: String = row.get(0).map_err(classify_sqlite_error)?;
                let count_i64: i64 = row.get(1).map_err(classify_sqlite_error)?;
                let count = usize::try_from(count_i64).unwrap_or(0);
                match OutboxStatus::from_sql(&raw_status)? {
                    OutboxStatus::Pending => counts.pending = count,
                    OutboxStatus::HeldForQuietHours => counts.held_for_quiet_hours = count,
                    OutboxStatus::Delivered => counts.delivered = count,
                    OutboxStatus::Merged => counts.merged = count,
                    OutboxStatus::LocalRetained => counts.local_retained = count,
                    OutboxStatus::DeadLetter => counts.dead_letter = count,
                }
            }
            Ok(counts)
        })
    }

    pub fn save_task_checkpoint(&self, checkpoint: &TaskCheckpoint) -> Result<(), DaemonError> {
        reported::save_task_checkpoint(&self.store, checkpoint)
    }

    pub fn load_task_checkpoint(
        &self,
        workspace: Option<&str>,
    ) -> Result<Option<TaskCheckpoint>, DaemonError> {
        reported::load_task_checkpoint(&self.store, workspace)
    }

    pub fn clear_task_checkpoint(&self, scope_key: &str) -> Result<bool, DaemonError> {
        reported::clear_task_checkpoint(&self.store, scope_key)
    }

    pub fn recent_notifications_prompt(
        &self,
        workspace: Option<&str>,
        since_ms: i64,
    ) -> Option<String> {
        reported::recent_notifications_prompt(&self.store, workspace, since_ms)
    }
}

pub(crate) const OUTBOX_SELECT_COLUMNS: &str = "
    delivery_id, target_json, level, title, body, reply_to_message_id,
    approval_id, actions_json, attachments_json, topic_key, workspace, status, attempt_count,
    next_attempt_at_ms, created_at_ms, updated_at_ms, delivered_at_ms,
    external_message_id, last_error, merged_into_delivery_id
";

pub(crate) fn clean_opt_string(input: Option<String>) -> Option<String> {
    input.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty())
}

fn enforce_and_populate_run_context(
    run_ctx: &RunOutboxContext,
    request: &mut OutboxEnqueueRequest,
) -> Result<(), DaemonError> {
    if matches!(request.target, OutboxTarget::DefaultOwner)
        && !matches!(run_ctx.target(), OutboxTarget::DefaultOwner)
    {
        request.target = run_ctx.target().clone();
    }
    if request.workspace.is_none() {
        request.workspace = run_ctx.workspace().map(str::to_owned);
    }
    if !request.attachments.is_empty() {
        if request.attachments.len() > MAX_OUTBOUND_ATTACHMENTS {
            return Err(DaemonError::InvalidInput(format!(
                "outbox delivery accepts at most {MAX_OUTBOUND_ATTACHMENTS} attachments (got {})",
                request.attachments.len()
            )));
        }
        let mut validated = Vec::with_capacity(request.attachments.len());
        for attachment in &request.attachments {
            validated.push(validate_outbound_attachment_path(
                &attachment.path,
                &attachment.name,
                run_ctx.allowed_attachment_roots(),
                run_ctx.agent_dir(),
            )?);
        }
        request.attachments = validated;
    }

    if request.reply_to_message_id.is_none() {
        request.reply_to_message_id = run_ctx.reply_to_message_id().map(str::to_owned);
    }
    Ok(())
}

fn canonical_thread_key(thread: &ThreadKey) -> Result<String, DaemonError> {
    serde_json::to_string(&(
        &thread.channel_id,
        &thread.conversation_id,
        &thread.thread_id,
    ))
    .map_err(|error| {
        DaemonError::FatalStorage(format!("failed to serialize canonical ThreadKey: {error}"))
    })
}

fn default_owner_route_in_conn(conn: &Connection) -> Result<Option<ThreadKey>, DaemonError> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT value_json FROM daemon_meta WHERE key = ?1",
            params![DEFAULT_OWNER_ROUTE_META_KEY],
            |row| row.get(0),
        )
        .optional()
        .map_err(classify_sqlite_error)?;
    match raw {
        Some(json) => serde_json::from_str(&json).map(Some).map_err(|error| {
            DaemonError::FatalStorage(format!(
                "corrupt default_owner_route JSON in daemon_meta: {error}"
            ))
        }),
        None => Ok(None),
    }
}

pub(crate) fn insert_outbox_record_in_tx(
    tx: &Transaction<'_>,
    record: &OutboxRecord,
) -> Result<(), DaemonError> {
    let target_thread_key = match &record.target {
        Some(thread) => Some(canonical_thread_key(thread)?),
        None => None,
    };
    let target_json = match &record.target {
        Some(thread) => Some(serde_json::to_string(thread).map_err(|error| {
            DaemonError::FatalStorage(format!("failed to serialize Outbox ThreadKey: {error}"))
        })?),
        None => None,
    };
    let level_json = serde_json::to_string(&record.level).map_err(|error| {
        DaemonError::FatalStorage(format!("failed to serialize OutboundLevel: {error}"))
    })?;
    let actions_json = serde_json::to_string(&record.actions).map_err(|error| {
        DaemonError::FatalStorage(format!(
            "failed to serialize OutboundActionButton list: {error}"
        ))
    })?;
    let attachments_json = serde_json::to_string(&record.attachments).map_err(|error| {
        DaemonError::FatalStorage(format!(
            "failed to serialize OutboundAttachment list: {error}"
        ))
    })?;

    tx.execute(
        "INSERT INTO outbox_items (
            delivery_id, target_thread_key, target_json, level, title, body,
            reply_to_message_id, approval_id, actions_json, attachments_json, topic_key, workspace,
            status, attempt_count, next_attempt_at_ms, created_at_ms, updated_at_ms,
            delivered_at_ms, external_message_id, last_error, merged_into_delivery_id
         ) VALUES (
            ?1, ?2, ?3, ?4, ?5, ?6,
            ?7, ?8, ?9, ?10, ?11, ?12,
            ?13, ?14, ?15, ?16, ?17,
            ?18, ?19, ?20, ?21
         )",
        params![
            record.delivery_id,
            target_thread_key,
            target_json,
            level_json,
            record.title,
            record.body,
            record.reply_to_message_id,
            record.approval_id,
            actions_json,
            attachments_json,
            record.topic_key,
            record.workspace,
            record.status.as_sql(),
            i64::from(record.attempt_count),
            record.next_attempt_at_ms,
            record.created_at_ms,
            record.updated_at_ms,
            record.delivered_at_ms,
            record.external_message_id,
            record.last_error,
            record.merged_into_delivery_id
        ],
    )
    .map_err(classify_sqlite_error)?;
    Ok(())
}

pub(crate) fn decode_outbox_row(row: &rusqlite::Row<'_>) -> Result<OutboxRecord, DaemonError> {
    let delivery_id: String = row.get(0).map_err(classify_sqlite_error)?;
    let target_json: Option<String> = row.get(1).map_err(classify_sqlite_error)?;
    let level_json: String = row.get(2).map_err(classify_sqlite_error)?;
    let title: Option<String> = row.get(3).map_err(classify_sqlite_error)?;
    let body: String = row.get(4).map_err(classify_sqlite_error)?;
    let reply_to_message_id: Option<String> = row.get(5).map_err(classify_sqlite_error)?;
    let approval_id: Option<String> = row.get(6).map_err(classify_sqlite_error)?;
    let actions_json: String = row.get(7).map_err(classify_sqlite_error)?;
    let attachments_json: String = row.get(8).map_err(classify_sqlite_error)?;
    let topic_key: Option<String> = row.get(9).map_err(classify_sqlite_error)?;
    let workspace: Option<String> = row.get(10).map_err(classify_sqlite_error)?;
    let status_sql: String = row.get(11).map_err(classify_sqlite_error)?;
    let attempt_count_i64: i64 = row.get(12).map_err(classify_sqlite_error)?;
    let next_attempt_at_ms: i64 = row.get(13).map_err(classify_sqlite_error)?;
    let created_at_ms: i64 = row.get(14).map_err(classify_sqlite_error)?;
    let updated_at_ms: i64 = row.get(15).map_err(classify_sqlite_error)?;
    let delivered_at_ms: Option<i64> = row.get(16).map_err(classify_sqlite_error)?;
    let external_message_id: Option<String> = row.get(17).map_err(classify_sqlite_error)?;
    let last_error: Option<String> = row.get(18).map_err(classify_sqlite_error)?;
    let merged_into_delivery_id: Option<String> = row.get(19).map_err(classify_sqlite_error)?;

    let target: Option<ThreadKey> = match target_json {
        Some(raw) => Some(serde_json::from_str(&raw).map_err(|error| {
            DaemonError::FatalStorage(format!(
                "corrupt outbox_items.target_json for {delivery_id}: {error}"
            ))
        })?),
        None => None,
    };
    let level: OutboundLevel = serde_json::from_str(&level_json).map_err(|error| {
        DaemonError::FatalStorage(format!(
            "corrupt outbox_items.level for {delivery_id}: {error}"
        ))
    })?;
    let actions: Vec<OutboundActionButton> =
        serde_json::from_str(&actions_json).map_err(|error| {
            DaemonError::FatalStorage(format!(
                "corrupt outbox_items.actions_json for {delivery_id}: {error}"
            ))
        })?;
    let attachments: Vec<OutboundAttachment> =
        serde_json::from_str(&attachments_json).map_err(|error| {
            DaemonError::FatalStorage(format!(
                "corrupt outbox_items.attachments_json for {delivery_id}: {error}"
            ))
        })?;
    let status = OutboxStatus::from_sql(&status_sql)?;

    Ok(OutboxRecord {
        delivery_id,
        target,
        level,
        title,
        body,
        reply_to_message_id,
        approval_id,
        actions,
        attachments,
        topic_key,
        workspace,
        status,
        attempt_count: u32::try_from(attempt_count_i64).unwrap_or(u32::MAX),
        next_attempt_at_ms,
        created_at_ms,
        updated_at_ms,
        delivered_at_ms,
        external_message_id,
        last_error,
        merged_into_delivery_id,
    })
}

pub(crate) fn format_merged_digest_body(group: &[OutboxRecord]) -> String {
    let mut sections = Vec::with_capacity(group.len());
    for (idx, item) in group.iter().enumerate() {
        let heading = item.title.as_deref().unwrap_or("Digest Update");
        sections.push(format!("### {}. {}\n{}", idx + 1, heading, item.body));
    }
    sections.join("\n\n")
}
