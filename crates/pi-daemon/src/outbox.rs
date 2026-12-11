use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use chrono::{DateTime, Duration as ChronoDuration, NaiveDateTime, NaiveTime, TimeZone, Utc};
use chrono_tz::Tz;
use pi_plugin::AbortSignal;
use pi_plugin::channel::{
    ChannelDeliveryError, ChannelPluginDriver, InboundEnvelope, InboundKind, OutboundActionButton,
    OutboundAttachment, OutboundDelivery, OutboundLevel, ReplyPolicy, ThreadKey,
};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::pairing::require_non_empty;
use crate::store::classify_sqlite_error;
use crate::tools::{MAX_OUTBOUND_ATTACHMENTS, validate_outbound_attachment_path};
use crate::{AccessProfile, DaemonError, DaemonStore, InboxClaim, PairingService};

/// 48-hour anti-nag retention window for the rolling notification ledger.
pub const NOTIFICATION_LEDGER_WINDOW_MS: i64 = 48 * 60 * 60 * 1_000;

/// Strict byte ceiling (<1,000 tokens) for [`DurableOutbox::recent_notifications_prompt`].
pub const MAX_RECENT_NOTIFICATIONS_PROMPT_BYTES: usize = 3_500;

const QUIET_HOURS_META_KEY: &str = "quiet_hours_config";
const DEFAULT_OWNER_ROUTE_META_KEY: &str = "default_owner_route";
const NOTIFICATION_LOG_PRUNE_AGE_MS: i64 = 7 * 24 * 60 * 60 * 1_000;
const DEFAULT_OUTBOX_LEASE_TTL_MS: i64 = 60_000;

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

/// Personal Quiet Hours configuration (e.g. `23:00–08:30 Asia/Shanghai`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuietHoursConfig {
    pub enabled: bool,
    /// 24-hour `HH:MM` start time in `timezone` (e.g. `"23:00"`).
    pub start_hm: String,
    /// 24-hour `HH:MM` end time in `timezone` (e.g. `"08:30"`).
    pub end_hm: String,
    /// IANA timezone identifier (e.g. `"Asia/Shanghai"`).
    pub timezone: String,
}

impl QuietHoursConfig {
    pub fn new(
        start_hm: impl Into<String>,
        end_hm: impl Into<String>,
        timezone: impl Into<String>,
    ) -> Result<Self, DaemonError> {
        let cfg = Self {
            enabled: true,
            start_hm: start_hm.into().trim().to_owned(),
            end_hm: end_hm.into().trim().to_owned(),
            timezone: timezone.into().trim().to_owned(),
        };
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn disabled() -> Self {
        Self {
            enabled: false,
            start_hm: "23:00".to_owned(),
            end_hm: "08:30".to_owned(),
            timezone: "UTC".to_owned(),
        }
    }

    pub fn validate(&self) -> Result<(), DaemonError> {
        let start = parse_hm(&self.start_hm, "quiet_hours.start_hm")?;
        let end = parse_hm(&self.end_hm, "quiet_hours.end_hm")?;
        let _tz = parse_timezone(&self.timezone)?;
        if self.enabled && start == end {
            return Err(DaemonError::InvalidInput(
                "quiet_hours start_hm and end_hm must not be identical when enabled".to_owned(),
            ));
        }
        Ok(())
    }

    /// If `now_ms` falls within the active Quiet Hours window, returns `Some(window_end_ms)`.
    pub fn active_window_end_ms(&self, now_ms: i64) -> Result<Option<i64>, DaemonError> {
        if !self.enabled {
            return Ok(None);
        }
        let start = parse_hm(&self.start_hm, "quiet_hours.start_hm")?;
        let end = parse_hm(&self.end_hm, "quiet_hours.end_hm")?;
        if start == end {
            return Ok(None);
        }
        let tz = parse_timezone(&self.timezone)?;
        let utc_now = DateTime::<Utc>::from_timestamp_millis(now_ms).ok_or_else(|| {
            DaemonError::InvalidInput(format!("timestamp out of range: {now_ms}"))
        })?;
        let local_now = utc_now.with_timezone(&tz);
        let local_time = local_now.time();
        let local_date = local_now.date_naive();

        let end_date = if start < end {
            if local_time >= start && local_time < end {
                Some(local_date)
            } else {
                None
            }
        } else if local_time >= start {
            Some(local_date.succ_opt().ok_or_else(|| {
                DaemonError::InvalidInput("quiet_hours end date overflow".to_owned())
            })?)
        } else if local_time < end {
            Some(local_date)
        } else {
            None
        };

        let Some(target_date) = end_date else {
            return Ok(None);
        };

        let naive_end = NaiveDateTime::new(target_date, end);
        let resolved_end = resolve_local_datetime_earliest(tz, naive_end)?;
        Ok(Some(resolved_end.timestamp_millis().max(now_ms + 1)))
    }
}

fn parse_hm(raw: &str, field_name: &str) -> Result<NaiveTime, DaemonError> {
    let trimmed = raw.trim();
    let Some((h_str, m_str)) = trimmed.split_once(':') else {
        return Err(DaemonError::InvalidInput(format!(
            "{field_name} must be in HH:MM 24-hour format (got {trimmed:?})"
        )));
    };
    if h_str.len() != 2
        || m_str.len() != 2
        || !h_str.bytes().all(|b| b.is_ascii_digit())
        || !m_str.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(DaemonError::InvalidInput(format!(
            "{field_name} must be in two-digit HH:MM 24-hour format (got {trimmed:?})"
        )));
    }
    let hour: u32 = h_str.parse().map_err(|_| {
        DaemonError::InvalidInput(format!("invalid hour in {field_name}: {trimmed:?}"))
    })?;
    let min: u32 = m_str.parse().map_err(|_| {
        DaemonError::InvalidInput(format!("invalid minute in {field_name}: {trimmed:?}"))
    })?;
    NaiveTime::from_hms_opt(hour, min, 0).ok_or_else(|| {
        DaemonError::InvalidInput(format!("{field_name} out of 24-hour range: {trimmed:?}"))
    })
}

fn parse_timezone(raw: &str) -> Result<Tz, DaemonError> {
    raw.trim().parse::<Tz>().map_err(|error| {
        DaemonError::InvalidInput(format!("invalid IANA timezone {raw:?}: {error}"))
    })
}

fn resolve_local_datetime_earliest(
    tz: Tz,
    naive: NaiveDateTime,
) -> Result<DateTime<Tz>, DaemonError> {
    for minute_offset in 0..=180_i64 {
        let candidate = naive + ChronoDuration::minutes(minute_offset);
        if let Some(resolved) = tz.from_local_datetime(&candidate).earliest() {
            return Ok(resolved);
        }
    }
    Err(DaemonError::InvalidInput(format!(
        "could not resolve local time {naive} in timezone {tz}"
    )))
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

/// Structured progress note persisted across discrete Sleep-Wake runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskCheckpoint {
    pub scope_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting_for: Option<String>,
    pub updated_at_ms: i64,
}

impl TaskCheckpoint {
    pub fn for_workspace(
        workspace: impl Into<String>,
        summary: impl Into<String>,
        waiting_for: Option<String>,
        updated_at_ms: i64,
    ) -> Self {
        let ws = workspace.into();
        Self {
            scope_key: ws.clone(),
            workspace: Some(ws),
            summary: summary.into(),
            waiting_for,
            updated_at_ms,
        }
    }

    pub fn global(
        summary: impl Into<String>,
        waiting_for: Option<String>,
        updated_at_ms: i64,
    ) -> Self {
        Self {
            scope_key: "global".to_owned(),
            workspace: None,
            summary: summary.into(),
            waiting_for,
            updated_at_ms,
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
        let workspace = match &claim.access_profile {
            AccessProfile::GuestOncall { workspace } => Some(workspace.clone()),
            AccessProfile::Owner { .. } => claim
                .envelopes
                .iter()
                .rev()
                .find_map(|env| env.kind.workspace_hint().map(str::to_owned)),
        };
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
        if let AccessProfile::GuestOncall { ref workspace } = access_profile
            && self.workspace.is_none()
        {
            self.workspace = Some(workspace.clone());
        }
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

/// Exponential backoff configuration used by [`OutboxDispatcher`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OutboxRetryPolicy {
    pub max_attempts: u32,
    pub base_backoff_ms: u64,
    pub max_backoff_ms: u64,
}

impl Default for OutboxRetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: 5,
            base_backoff_ms: 1_000,
            max_backoff_ms: 60_000,
        }
    }
}

impl OutboxRetryPolicy {
    fn next_delay_ms(self, attempt_num: u32, retry_after_ms: Option<u64>) -> u64 {
        if let Some(explicit_ms) = retry_after_ms {
            return explicit_ms;
        }
        let shift = attempt_num.saturating_sub(1).min(20);
        let factor = 1_u64 << shift;
        self.base_backoff_ms
            .saturating_mul(factor)
            .min(self.max_backoff_ms)
    }
}

/// Summary counters returned by [`OutboxDispatcher::dispatch_due`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DispatchReport {
    pub merged_groups: usize,
    pub merged_items: usize,
    pub delivered: usize,
    pub retried: usize,
    pub local_retained: usize,
    pub dead_lettered: usize,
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
        config.validate()?;
        let json = serde_json::to_string(&config).map_err(|error| {
            DaemonError::FatalStorage(format!("failed to serialize QuietHoursConfig: {error}"))
        })?;
        self.store.with_immediate_tx(|tx| {
            tx.execute(
                "INSERT INTO daemon_meta (key, value_json, updated_at_ms)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(key) DO UPDATE SET
                     value_json = excluded.value_json,
                     updated_at_ms = excluded.updated_at_ms",
                params![QUIET_HOURS_META_KEY, json, now_ms],
            )
            .map_err(classify_sqlite_error)?;
            Ok(())
        })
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
        let scope_key = require_non_empty(&checkpoint.scope_key, "checkpoint.scope_key")?;
        let summary = require_non_empty(&checkpoint.summary, "checkpoint.summary")?;
        let workspace = clean_opt_string(checkpoint.workspace.clone());
        let waiting_for = clean_opt_string(checkpoint.waiting_for.clone());

        self.store.with_immediate_tx(|tx| {
            tx.execute(
                "INSERT INTO task_checkpoints (
                    scope_key, workspace, summary, waiting_for, updated_at_ms
                 ) VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(scope_key) DO UPDATE SET
                     workspace = excluded.workspace,
                     summary = excluded.summary,
                     waiting_for = excluded.waiting_for,
                     updated_at_ms = excluded.updated_at_ms",
                params![
                    scope_key,
                    workspace,
                    summary,
                    waiting_for,
                    checkpoint.updated_at_ms
                ],
            )
            .map_err(classify_sqlite_error)?;
            Ok(())
        })
    }

    pub fn load_task_checkpoint(
        &self,
        workspace: Option<&str>,
    ) -> Result<Option<TaskCheckpoint>, DaemonError> {
        let ws = workspace.map(str::trim).filter(|s| !s.is_empty());
        self.store
            .with_conn(|conn| load_task_checkpoint_in_conn(conn, ws))
    }

    pub fn recent_notifications_prompt(
        &self,
        workspace: Option<&str>,
        since_ms: i64,
    ) -> Option<String> {
        let ws = workspace.map(str::trim).filter(|s| !s.is_empty());
        let (checkpoint, entries) = self
            .store
            .with_conn(|conn| {
                let cp = load_task_checkpoint_in_conn(conn, ws)?;
                let logs = query_recent_notification_logs(conn, ws, since_ms)?;
                Ok((cp, logs))
            })
            .ok()?;

        if checkpoint.is_none() && entries.is_empty() {
            return None;
        }

        const HARD_CAP: usize = MAX_RECENT_NOTIFICATIONS_PROMPT_BYTES - 1;

        let mut prompt = String::from(
            "## Recent Outbox Context (48h Anti-Nag)\n\
             If current findings match an already-notified topic below with no severity escalation, \
             do NOT call `outbox_send` again; finish silently.",
        );

        if let Some(cp) = checkpoint {
            prompt.push_str("\n\n### Task Checkpoint\n- Summary: ");
            prompt.push_str(&single_line_truncated(&cp.summary, 600));
            if let Some(waiting) = cp.waiting_for.as_deref() {
                prompt.push_str("\n- Waiting for: ");
                prompt.push_str(&single_line_truncated(waiting, 300));
            }
        }

        if !entries.is_empty() {
            let section_header = "\n\n### Sent Notifications (last 48h)\n";
            if prompt.len() + section_header.len() < HARD_CAP {
                prompt.push_str(section_header);
                let base_len = prompt.len();

                // `entries` are ordered newest -> oldest (`created_at_ms DESC, seq DESC`).
                let formatted_newest_first: Vec<String> = entries
                    .iter()
                    .map(format_notification_ledger_line)
                    .collect();

                let mut kept_newest_first: Vec<&str> = Vec::new();
                let mut kept_bytes = 0_usize;
                let total_entries = formatted_newest_first.len();

                for (idx, line) in formatted_newest_first.iter().enumerate() {
                    let remaining_older = total_entries.saturating_sub(idx + 1);
                    let omitted_notice_bytes = if remaining_older > 0 {
                        format!("- (... {remaining_older} older notifications omitted ...)\n").len()
                    } else {
                        0
                    };
                    if base_len + kept_bytes + line.len() + omitted_notice_bytes <= HARD_CAP {
                        kept_newest_first.push(line.as_str());
                        kept_bytes += line.len();
                    } else {
                        break;
                    }
                }

                let omitted_count = total_entries.saturating_sub(kept_newest_first.len());
                if omitted_count > 0 {
                    let notice =
                        format!("- (... {omitted_count} older notifications omitted ...)\n");
                    if prompt.len() + notice.len() <= HARD_CAP {
                        prompt.push_str(&notice);
                    }
                }
                for line in kept_newest_first.into_iter().rev() {
                    if prompt.len() + line.len() <= HARD_CAP {
                        prompt.push_str(line);
                    }
                }
            }
        }

        truncate_utf8_in_place(&mut prompt, HARD_CAP);
        Some(prompt)
    }
}

/// Asynchronous Outbox delivery worker routing due items through [`ChannelPluginDriver`].
#[derive(Debug, Clone)]
pub struct OutboxDispatcher {
    outbox: DurableOutbox,
    retry_policy: OutboxRetryPolicy,
    lease_ttl_ms: i64,
}

impl OutboxDispatcher {
    pub fn new(outbox: DurableOutbox) -> Self {
        Self {
            outbox,
            retry_policy: OutboxRetryPolicy::default(),
            lease_ttl_ms: DEFAULT_OUTBOX_LEASE_TTL_MS,
        }
    }

    pub fn with_retry_policy(mut self, retry_policy: OutboxRetryPolicy) -> Self {
        self.retry_policy = retry_policy;
        self
    }

    pub fn with_lease_ttl_ms(mut self, lease_ttl_ms: i64) -> Self {
        self.lease_ttl_ms = lease_ttl_ms.max(1);
        self
    }

    pub fn outbox(&self) -> &DurableOutbox {
        &self.outbox
    }

    pub fn retry_policy(&self) -> OutboxRetryPolicy {
        self.retry_policy
    }

    pub async fn dispatch_due(
        &self,
        driver: &ChannelPluginDriver,
        now_ms: i64,
    ) -> Result<DispatchReport, DaemonError> {
        let (_abort, signal) = pi_plugin::AbortHandle::new();
        self.dispatch_due_with_signal(driver, now_ms, signal).await
    }

    pub async fn dispatch_due_with_signal(
        &self,
        driver: &ChannelPluginDriver,
        now_ms: i64,
        signal: AbortSignal,
    ) -> Result<DispatchReport, DaemonError> {
        let mut report = self.release_and_merge_quiet_hours_due(now_ms)?;
        let (claim_token, due_pending) = self.claim_due_pending(now_ms)?;

        for (idx, record) in due_pending.iter().enumerate() {
            if signal.is_aborted() {
                self.restore_aborted_claims(&claim_token, &due_pending[idx..], now_ms)?;
                break;
            }
            let Some(delivery) = record.to_outbound_delivery() else {
                self.mark_local_retained(&record.delivery_id, &claim_token, None, now_ms)?;
                report.local_retained += 1;
                continue;
            };

            match driver.deliver(delivery, signal.child()).await {
                Ok(receipt) => {
                    let delivered_at = receipt.delivered_at_ms.unwrap_or(now_ms);
                    self.mark_delivered(
                        &record.delivery_id,
                        &claim_token,
                        record.attempt_count.saturating_add(1),
                        delivered_at,
                        receipt.external_message_id.as_deref(),
                        now_ms,
                    )?;
                    report.delivered += 1;
                }
                Err(ChannelDeliveryError::UnknownChannel { channel_id }) => {
                    self.mark_local_retained(
                        &record.delivery_id,
                        &claim_token,
                        Some(&format!("no active channel registered for {channel_id}")),
                        now_ms,
                    )?;
                    report.local_retained += 1;
                }
                Err(ChannelDeliveryError::Aborted) => {
                    self.restore_aborted_claims(&claim_token, &due_pending[idx..], now_ms)?;
                    break;
                }
                Err(ChannelDeliveryError::Permanent { message }) => {
                    self.mark_dead_letter(
                        &record.delivery_id,
                        &claim_token,
                        record.attempt_count.saturating_add(1),
                        &message,
                        now_ms,
                    )?;
                    report.dead_lettered += 1;
                }
                Err(ChannelDeliveryError::Retryable {
                    message,
                    retry_after_ms,
                }) => {
                    let next_attempts = record.attempt_count.saturating_add(1);
                    let max_attempts = self.retry_policy.max_attempts.max(1);
                    if next_attempts >= max_attempts {
                        self.mark_dead_letter(
                            &record.delivery_id,
                            &claim_token,
                            next_attempts,
                            &message,
                            now_ms,
                        )?;
                        report.dead_lettered += 1;
                    } else {
                        let delay_ms = self
                            .retry_policy
                            .next_delay_ms(next_attempts, retry_after_ms);
                        let next_attempt_at_ms =
                            now_ms.saturating_add(i64::try_from(delay_ms).unwrap_or(i64::MAX));
                        self.schedule_retry(
                            &record.delivery_id,
                            &claim_token,
                            next_attempts,
                            next_attempt_at_ms,
                            &message,
                            now_ms,
                        )?;
                        report.retried += 1;
                    }
                }
            }
        }

        Ok(report)
    }

    fn release_and_merge_quiet_hours_due(
        &self,
        now_ms: i64,
    ) -> Result<DispatchReport, DaemonError> {
        self.outbox.store.with_immediate_tx(|tx| {
            let mut report = DispatchReport::default();
            let quiet = quiet_hours_in_conn(tx)?;
            if quiet.active_window_end_ms(now_ms)?.is_some() {
                return Ok(report);
            }

            let held_items = {
                let mut stmt = tx
                    .prepare(&format!(
                        "SELECT {OUTBOX_SELECT_COLUMNS}
                         FROM outbox_items
                         WHERE status = 'held_for_quiet_hours'
                           AND next_attempt_at_ms <= ?1
                         ORDER BY seq ASC"
                    ))
                    .map_err(classify_sqlite_error)?;
                let mut rows = stmt.query(params![now_ms]).map_err(classify_sqlite_error)?;
                let mut items = Vec::new();
                while let Some(row) = rows.next().map_err(classify_sqlite_error)? {
                    items.push(decode_outbox_row(row)?);
                }
                items
            };

            if held_items.is_empty() {
                return Ok(report);
            }

            type QuietMergeGroupKey = (Option<ThreadKey>, Option<String>);
            let mut groups: Vec<(QuietMergeGroupKey, Vec<OutboxRecord>)> = Vec::new();
            for item in held_items {
                let key = (item.target.clone(), item.workspace.clone());
                if let Some((_, bucket)) = groups.iter_mut().find(|(existing, _)| existing == &key)
                {
                    bucket.push(item);
                } else {
                    groups.push((key, vec![item]));
                }
            }

            for ((target, workspace), group) in groups {
                if group.len() == 1 {
                    let single = &group[0];
                    if target.is_none() {
                        tx.execute(
                            "UPDATE outbox_items
                             SET status = 'local_retained',
                                 updated_at_ms = ?1
                             WHERE delivery_id = ?2",
                            params![now_ms, single.delivery_id],
                        )
                        .map_err(classify_sqlite_error)?;
                        report.local_retained += 1;
                    } else {
                        tx.execute(
                            "UPDATE outbox_items
                             SET status = 'pending',
                                 next_attempt_at_ms = ?1,
                                 updated_at_ms = ?1
                             WHERE delivery_id = ?2",
                            params![now_ms, single.delivery_id],
                        )
                        .map_err(classify_sqlite_error)?;
                    }
                    continue;
                }

                report.merged_groups += 1;
                report.merged_items += group.len();

                let merged_id = Uuid::now_v7().to_string();
                let merged_title = match workspace.as_deref() {
                    Some(ws) => format!("Quiet Hours Digest ({ws} — {} items)", group.len()),
                    None => format!("Quiet Hours Digest ({} items)", group.len()),
                };
                let merged_body = format_merged_digest_body(&group);
                let merged_status = if target.is_some() {
                    OutboxStatus::Pending
                } else {
                    report.local_retained += 1;
                    OutboxStatus::LocalRetained
                };

                let merged_attachments: Vec<OutboundAttachment> = group
                    .iter()
                    .flat_map(|item| item.attachments.iter().cloned())
                    .take(MAX_OUTBOUND_ATTACHMENTS)
                    .collect();

                let merged_record = OutboxRecord {
                    delivery_id: merged_id.clone(),
                    target,
                    level: OutboundLevel::Digest,
                    title: Some(merged_title),
                    body: merged_body,
                    reply_to_message_id: None,
                    approval_id: None,
                    actions: Vec::new(),
                    attachments: merged_attachments,
                    topic_key: None,
                    workspace,
                    status: merged_status,
                    attempt_count: 0,
                    next_attempt_at_ms: now_ms,
                    created_at_ms: now_ms,
                    updated_at_ms: now_ms,
                    delivered_at_ms: None,
                    external_message_id: None,
                    last_error: None,
                    merged_into_delivery_id: None,
                };
                insert_outbox_record_in_tx(tx, &merged_record)?;

                for constituent in &group {
                    tx.execute(
                        "UPDATE outbox_items
                         SET status = 'merged',
                             merged_into_delivery_id = ?1,
                             updated_at_ms = ?2
                         WHERE delivery_id = ?3",
                        params![merged_id, now_ms, constituent.delivery_id],
                    )
                    .map_err(classify_sqlite_error)?;
                }
            }

            Ok(report)
        })
    }

    fn claim_due_pending(&self, now_ms: i64) -> Result<(String, Vec<OutboxRecord>), DaemonError> {
        let claim_token = Uuid::now_v7().to_string();
        let lease_until_ms = now_ms.saturating_add(self.lease_ttl_ms);

        self.outbox.store.with_immediate_tx(|tx| {
            let items = {
                let mut stmt = tx
                    .prepare(&format!(
                        "SELECT {OUTBOX_SELECT_COLUMNS}
                         FROM outbox_items
                         WHERE status = 'pending'
                           AND next_attempt_at_ms <= ?1
                           AND (claim_token IS NULL OR lease_until_ms IS NULL OR lease_until_ms <= ?1)
                         ORDER BY next_attempt_at_ms ASC, seq ASC"
                    ))
                    .map_err(classify_sqlite_error)?;
                let mut rows = stmt.query(params![now_ms]).map_err(classify_sqlite_error)?;
                let mut claimed = Vec::new();
                while let Some(row) = rows.next().map_err(classify_sqlite_error)? {
                    claimed.push(decode_outbox_row(row)?);
                }
                claimed
            };

            for item in &items {
                tx.execute(
                    "UPDATE outbox_items
                     SET claim_token = ?1,
                         lease_until_ms = ?2,
                         updated_at_ms = ?3
                     WHERE delivery_id = ?4
                       AND status = 'pending'",
                    params![claim_token, lease_until_ms, now_ms, item.delivery_id],
                )
                .map_err(classify_sqlite_error)?;
            }

            Ok((claim_token, items))
        })
    }

    fn restore_aborted_claims(
        &self,
        claim_token: &str,
        remaining: &[OutboxRecord],
        now_ms: i64,
    ) -> Result<(), DaemonError> {
        if remaining.is_empty() {
            return Ok(());
        }
        self.outbox.store.with_immediate_tx(|tx| {
            for item in remaining {
                tx.execute(
                    "UPDATE outbox_items
                     SET status = 'pending',
                         next_attempt_at_ms = ?1,
                         claim_token = NULL,
                         lease_until_ms = NULL,
                         updated_at_ms = ?1
                     WHERE delivery_id = ?2
                       AND claim_token = ?3",
                    params![now_ms, item.delivery_id, claim_token],
                )
                .map_err(classify_sqlite_error)?;
            }
            Ok(())
        })
    }

    fn mark_delivered(
        &self,
        delivery_id: &str,
        claim_token: &str,
        attempt_count: u32,
        delivered_at_ms: i64,
        external_message_id: Option<&str>,
        now_ms: i64,
    ) -> Result<(), DaemonError> {
        self.outbox.store.with_immediate_tx(|tx| {
            tx.execute(
                "UPDATE outbox_items
                 SET status = 'delivered',
                     attempt_count = ?1,
                     delivered_at_ms = ?2,
                     external_message_id = ?3,
                     last_error = NULL,
                     claim_token = NULL,
                     lease_until_ms = NULL,
                     updated_at_ms = ?4
                 WHERE delivery_id = ?5
                   AND claim_token = ?6",
                params![
                    i64::from(attempt_count),
                    delivered_at_ms,
                    external_message_id,
                    now_ms,
                    delivery_id,
                    claim_token
                ],
            )
            .map_err(classify_sqlite_error)?;
            Ok(())
        })
    }

    fn schedule_retry(
        &self,
        delivery_id: &str,
        claim_token: &str,
        attempt_count: u32,
        next_attempt_at_ms: i64,
        error_message: &str,
        now_ms: i64,
    ) -> Result<(), DaemonError> {
        self.outbox.store.with_immediate_tx(|tx| {
            tx.execute(
                "UPDATE outbox_items
                 SET status = 'pending',
                     attempt_count = ?1,
                     next_attempt_at_ms = ?2,
                     last_error = ?3,
                     claim_token = NULL,
                     lease_until_ms = NULL,
                     updated_at_ms = ?4
                 WHERE delivery_id = ?5
                   AND claim_token = ?6",
                params![
                    i64::from(attempt_count),
                    next_attempt_at_ms,
                    error_message,
                    now_ms,
                    delivery_id,
                    claim_token
                ],
            )
            .map_err(classify_sqlite_error)?;
            Ok(())
        })
    }

    fn mark_local_retained(
        &self,
        delivery_id: &str,
        claim_token: &str,
        reason: Option<&str>,
        now_ms: i64,
    ) -> Result<(), DaemonError> {
        self.outbox.store.with_immediate_tx(|tx| {
            tx.execute(
                "UPDATE outbox_items
                 SET status = 'local_retained',
                     last_error = COALESCE(?1, last_error),
                     claim_token = NULL,
                     lease_until_ms = NULL,
                     updated_at_ms = ?2
                 WHERE delivery_id = ?3
                   AND claim_token = ?4",
                params![reason, now_ms, delivery_id, claim_token],
            )
            .map_err(classify_sqlite_error)?;
            Ok(())
        })
    }

    fn mark_dead_letter(
        &self,
        delivery_id: &str,
        claim_token: &str,
        attempt_count: u32,
        error_message: &str,
        now_ms: i64,
    ) -> Result<(), DaemonError> {
        self.outbox.store.with_immediate_tx(|tx| {
            tx.execute(
                "UPDATE outbox_items
                 SET status = 'dead_letter',
                     attempt_count = ?1,
                     last_error = ?2,
                     claim_token = NULL,
                     lease_until_ms = NULL,
                     updated_at_ms = ?3
                 WHERE delivery_id = ?4
                   AND claim_token = ?5",
                params![
                    i64::from(attempt_count),
                    error_message,
                    now_ms,
                    delivery_id,
                    claim_token
                ],
            )
            .map_err(classify_sqlite_error)?;
            tx.execute(
                "DELETE FROM notification_log
                 WHERE delivery_id = ?1
                    OR delivery_id IN (
                        SELECT delivery_id
                        FROM outbox_items
                        WHERE merged_into_delivery_id = ?1
                    )",
                params![delivery_id],
            )
            .map_err(classify_sqlite_error)?;
            Ok(())
        })
    }
}

const OUTBOX_SELECT_COLUMNS: &str = "
    delivery_id, target_json, level, title, body, reply_to_message_id,
    approval_id, actions_json, attachments_json, topic_key, workspace, status, attempt_count,
    next_attempt_at_ms, created_at_ms, updated_at_ms, delivered_at_ms,
    external_message_id, last_error, merged_into_delivery_id
";

#[derive(Debug)]
struct NotificationLedgerEntry {
    topic_key: Option<String>,
    level: OutboundLevel,
    title: Option<String>,
    summary: String,
    created_at_ms: i64,
}

fn clean_opt_string(input: Option<String>) -> Option<String> {
    input.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty())
}

fn enforce_and_populate_run_context(
    run_ctx: &RunOutboxContext,
    request: &mut OutboxEnqueueRequest,
) -> Result<(), DaemonError> {
    match run_ctx.access_profile() {
        AccessProfile::GuestOncall {
            workspace: allowed_workspace,
        } => {
            let Some(guest_thread) = run_ctx.source_thread() else {
                return Err(DaemonError::InvalidInput(
                    "guest oncall session requires a bound source thread for outbox delivery"
                        .to_owned(),
                ));
            };
            match run_ctx.target() {
                OutboxTarget::DefaultOwner => {
                    return Err(DaemonError::InvalidInput(
                        "guest oncall session cannot route outbox messages to default_owner_route"
                            .to_owned(),
                    ));
                }
                OutboxTarget::Thread { thread } if thread != guest_thread => {
                    return Err(DaemonError::InvalidInput(
                        "guest oncall session target thread does not match bound source thread"
                            .to_owned(),
                    ));
                }
                OutboxTarget::Thread { .. } => {}
            }

            match &request.target {
                OutboxTarget::DefaultOwner => {
                    return Err(DaemonError::InvalidInput(
                        "guest oncall session cannot target default_owner_route".to_owned(),
                    ));
                }
                OutboxTarget::Thread { thread } if thread != guest_thread => {
                    return Err(DaemonError::InvalidInput(
                        "guest oncall session cannot route outbox messages outside its bound thread"
                            .to_owned(),
                    ));
                }
                OutboxTarget::Thread { .. } => {
                    request.target = OutboxTarget::thread(guest_thread.clone());
                }
            }

            if let Some(requested_ws) = clean_opt_string(request.workspace.take())
                && requested_ws != *allowed_workspace
            {
                return Err(DaemonError::InvalidInput(format!(
                    "guest oncall session is restricted to workspace {allowed_workspace:?} (got {requested_ws:?})"
                )));
            }
            if !request.attachments.is_empty() {
                return Err(DaemonError::InvalidInput(
                    "guest oncall session is not permitted to attach local files to outbox deliveries"
                        .to_owned(),
                ));
            }
            request.workspace = Some(allowed_workspace.clone());
        }
        AccessProfile::Owner { .. } => {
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
        }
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

fn quiet_hours_in_conn(conn: &Connection) -> Result<QuietHoursConfig, DaemonError> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT value_json FROM daemon_meta WHERE key = ?1",
            params![QUIET_HOURS_META_KEY],
            |row| row.get(0),
        )
        .optional()
        .map_err(classify_sqlite_error)?;
    match raw {
        Some(json) => serde_json::from_str(&json).map_err(|error| {
            DaemonError::FatalStorage(format!(
                "corrupt quiet_hours_config JSON in daemon_meta: {error}"
            ))
        }),
        None => Ok(QuietHoursConfig::disabled()),
    }
}

fn insert_outbox_record_in_tx(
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

fn should_record_in_notification_ledger(record: &OutboxRecord) -> bool {
    matches!(
        record.level,
        OutboundLevel::Urgent | OutboundLevel::Digest | OutboundLevel::ApprovalRequest
    ) || record.topic_key.is_some()
}

fn insert_notification_log_in_tx(
    tx: &Transaction<'_>,
    record: &OutboxRecord,
    now_ms: i64,
) -> Result<(), DaemonError> {
    let prune_before_ms = now_ms.saturating_sub(NOTIFICATION_LOG_PRUNE_AGE_MS);
    tx.execute(
        "DELETE FROM notification_log WHERE created_at_ms < ?1",
        params![prune_before_ms],
    )
    .map_err(classify_sqlite_error)?;

    let level_json = serde_json::to_string(&record.level).map_err(|error| {
        DaemonError::FatalStorage(format!("failed to serialize OutboundLevel: {error}"))
    })?;
    let summary = single_line_truncated(&record.body, 240);

    tx.execute(
        "INSERT OR REPLACE INTO notification_log (
            delivery_id, workspace, topic_key, level, title, summary, created_at_ms
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            record.delivery_id,
            record.workspace,
            record.topic_key,
            level_json,
            record.title,
            summary,
            record.created_at_ms
        ],
    )
    .map_err(classify_sqlite_error)?;
    Ok(())
}

fn decode_outbox_row(row: &rusqlite::Row<'_>) -> Result<OutboxRecord, DaemonError> {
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

fn load_task_checkpoint_in_conn(
    conn: &Connection,
    workspace: Option<&str>,
) -> Result<Option<TaskCheckpoint>, DaemonError> {
    let mapper = |row: &rusqlite::Row<'_>| {
        Ok(TaskCheckpoint {
            scope_key: row.get(0)?,
            workspace: row.get(1)?,
            summary: row.get(2)?,
            waiting_for: row.get(3)?,
            updated_at_ms: row.get(4)?,
        })
    };

    match workspace {
        Some(ws) => conn
            .query_row(
                "SELECT scope_key, workspace, summary, waiting_for, updated_at_ms
                 FROM task_checkpoints
                 WHERE workspace = ?1 OR scope_key = ?1
                 ORDER BY updated_at_ms DESC
                 LIMIT 1",
                params![ws],
                mapper,
            )
            .optional()
            .map_err(classify_sqlite_error),
        None => conn
            .query_row(
                "SELECT scope_key, workspace, summary, waiting_for, updated_at_ms
                 FROM task_checkpoints
                 WHERE workspace IS NULL OR scope_key = 'global'
                 ORDER BY updated_at_ms DESC
                 LIMIT 1",
                [],
                mapper,
            )
            .optional()
            .map_err(classify_sqlite_error),
    }
}

fn query_recent_notification_logs(
    conn: &Connection,
    workspace: Option<&str>,
    since_ms: i64,
) -> Result<Vec<NotificationLedgerEntry>, DaemonError> {
    let mut entries = Vec::new();
    match workspace {
        Some(ws) => {
            let mut stmt = conn
                .prepare(
                    "SELECT topic_key, level, title, summary, created_at_ms
                     FROM notification_log
                     WHERE workspace = ?1 AND created_at_ms >= ?2
                     ORDER BY created_at_ms DESC, seq DESC",
                )
                .map_err(classify_sqlite_error)?;
            let mut rows = stmt
                .query(params![ws, since_ms])
                .map_err(classify_sqlite_error)?;
            while let Some(row) = rows.next().map_err(classify_sqlite_error)? {
                entries.push(decode_notification_ledger_row(row)?);
            }
        }
        None => {
            let mut stmt = conn
                .prepare(
                    "SELECT topic_key, level, title, summary, created_at_ms
                     FROM notification_log
                     WHERE created_at_ms >= ?1
                     ORDER BY created_at_ms DESC, seq DESC",
                )
                .map_err(classify_sqlite_error)?;
            let mut rows = stmt
                .query(params![since_ms])
                .map_err(classify_sqlite_error)?;
            while let Some(row) = rows.next().map_err(classify_sqlite_error)? {
                entries.push(decode_notification_ledger_row(row)?);
            }
        }
    }
    Ok(entries)
}

fn decode_notification_ledger_row(
    row: &rusqlite::Row<'_>,
) -> Result<NotificationLedgerEntry, DaemonError> {
    let topic_key: Option<String> = row.get(0).map_err(classify_sqlite_error)?;
    let level_json: String = row.get(1).map_err(classify_sqlite_error)?;
    let title: Option<String> = row.get(2).map_err(classify_sqlite_error)?;
    let summary: String = row.get(3).map_err(classify_sqlite_error)?;
    let created_at_ms: i64 = row.get(4).map_err(classify_sqlite_error)?;
    let level: OutboundLevel = serde_json::from_str(&level_json).map_err(|error| {
        DaemonError::FatalStorage(format!("corrupt notification_log.level: {error}"))
    })?;
    Ok(NotificationLedgerEntry {
        topic_key,
        level,
        title,
        summary,
        created_at_ms,
    })
}

fn format_merged_digest_body(group: &[OutboxRecord]) -> String {
    let mut sections = Vec::with_capacity(group.len());
    for (idx, item) in group.iter().enumerate() {
        let heading = item.title.as_deref().unwrap_or("Digest Update");
        sections.push(format!("### {}. {}\n{}", idx + 1, heading, item.body));
    }
    sections.join("\n\n")
}

fn format_notification_ledger_line(entry: &NotificationLedgerEntry) -> String {
    let ts = DateTime::<Utc>::from_timestamp_millis(entry.created_at_ms)
        .map(|dt| dt.format("%Y-%m-%d %H:%MZ").to_string())
        .unwrap_or_else(|| entry.created_at_ms.to_string());
    let level_label = match entry.level {
        OutboundLevel::Urgent => "urgent",
        OutboundLevel::Digest => "digest",
        OutboundLevel::ApprovalRequest => "approval",
        OutboundLevel::DirectReply => "reply",
        OutboundLevel::Progress => "progress",
    };
    let topic_segment = match entry.topic_key.as_deref() {
        Some(topic) => format!(" topic={}", single_line_truncated(topic, 64)),
        None => String::new(),
    };
    let title_segment = match entry.title.as_deref() {
        Some(title) => format!(" ({})", single_line_truncated(title, 64)),
        None => String::new(),
    };
    let summary = single_line_truncated(&entry.summary, 160);
    format!("- [{ts}] [{level_label}]{topic_segment}{title_segment}: {summary}\n")
}

fn single_line_truncated(text: &str, max_bytes: usize) -> String {
    let mut collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.len() > max_bytes {
        let ellipsis = "...";
        let budget = max_bytes.saturating_sub(ellipsis.len());
        truncate_utf8_in_place(&mut collapsed, budget);
        collapsed.push_str(ellipsis);
    }
    collapsed
}

fn truncate_utf8_in_place(text: &mut String, max_bytes: usize) {
    if text.len() <= max_bytes {
        return;
    }
    let mut cut = max_bytes;
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    text.truncate(cut);
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use chrono::TimeZone;
    use chrono_tz::Asia::Shanghai;
    use pi_plugin::channel::{
        ChannelDeliveryError, ChannelPlugin, ChannelPluginDriver, ChannelPrincipal,
        InboundEnvelope, InboundKind, OutboundDelivery, OutboundLevel, OutboundReceipt,
        ReplyPolicy, ThreadKey,
    };
    use pi_plugin::{
        AbortHandle, AbortSignal, Environment, Tool, ToolCallId, ToolContext, ToolUpdateSink,
    };
    use serde_json::json;

    use super::*;
    use crate::{OutboxSendTool, PrivateDaemonDir};

    struct ScriptedChannel {
        channel_id: &'static str,
        delivered: Mutex<Vec<OutboundDelivery>>,
        outcomes: Mutex<VecDeque<Result<OutboundReceipt, ChannelDeliveryError>>>,
    }

    impl ScriptedChannel {
        fn new(channel_id: &'static str) -> Self {
            Self {
                channel_id,
                delivered: Mutex::new(Vec::new()),
                outcomes: Mutex::new(VecDeque::new()),
            }
        }

        fn push_outcome(&self, outcome: Result<OutboundReceipt, ChannelDeliveryError>) {
            self.outcomes.lock().unwrap().push_back(outcome);
        }

        fn deliveries(&self) -> Vec<OutboundDelivery> {
            self.delivered.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl ChannelPlugin for ScriptedChannel {
        type Options = ();

        fn channel_id(&self) -> &str {
            self.channel_id
        }

        async fn deliver(
            &self,
            item: OutboundDelivery,
            _signal: AbortSignal,
        ) -> Result<OutboundReceipt, ChannelDeliveryError> {
            if let Some(outcome) = self.outcomes.lock().unwrap().pop_front() {
                if outcome.is_ok() {
                    self.delivered.lock().unwrap().push(item);
                }
                return outcome;
            }
            let seq = {
                let mut guard = self.delivered.lock().unwrap();
                guard.push(item);
                guard.len()
            };
            Ok(OutboundReceipt::with_message_id(format!(
                "{}:msg-{seq}",
                self.channel_id
            )))
        }
    }

    fn shanghai_ms(year: i32, month: u32, day: u32, hour: u32, min: u32) -> i64 {
        Shanghai
            .with_ymd_and_hms(year, month, day, hour, min, 0)
            .single()
            .expect("unambiguous Shanghai timestamp")
            .timestamp_millis()
    }

    #[tokio::test]
    async fn alert_run_without_outbox_send_is_silent_while_conversational_prompt_auto_replies() {
        let sandbox = tempfile::tempdir().expect("create tempdir");
        let dir = PrivateDaemonDir::open(&sandbox.path().join("agent")).expect("open daemon dir");
        let store = DaemonStore::open(&dir).expect("open store");
        let pairing = PairingService::new(store.clone());
        let outbox = DurableOutbox::new(store, pairing.clone());
        let dispatcher = OutboxDispatcher::new(outbox.clone());

        let owner_dm = ThreadKey::new("feishu", "dm-alice");
        pairing
            .bind_owner("feishu", "user-alice", &owner_dm, true, 1_000)
            .expect("bind owner route");

        let channel = Arc::new(ScriptedChannel::new("feishu"));
        let driver = ChannelPluginDriver::new(vec![channel.clone()]).expect("build driver");

        // 1. Machine Alert run without `outbox_send` -> SilentRun (0 outbox items, 0 deliveries).
        let alert_env = InboundEnvelope::new(
            ThreadKey::new("local-webhook", "ci"),
            ChannelPrincipal::new("user-alice").with_verified_owner(true),
            InboundKind::Alert {
                title: "CPU check".to_owned(),
                body: "CPU 24%".to_owned(),
                coalesce_key: Some("cpu:prod".to_owned()),
                workspace_hint: Some("svc-order".to_owned()),
            },
        );
        let alert_ctx = RunOutboxContext::for_inbound(&alert_env);
        let alert_outcome = outbox
            .finalize_run_output(
                &alert_ctx,
                Some("Checked metrics; everything is healthy and normal."),
                2_000,
            )
            .expect("finalize silent alert");
        assert_eq!(alert_outcome, FinalizeRunOutcome::SilentRun);
        assert!(outbox.list_records().expect("list records").is_empty());

        // 2. TimerWake run without `outbox_send` -> SilentRun.
        let timer_env = InboundEnvelope::new(
            ThreadKey::new("timer", "job-nightly"),
            ChannelPrincipal::new("daemon-timer").with_verified_owner(true),
            InboundKind::TimerWake {
                job_id: "job-1".to_owned(),
                job_name: "nightly-health".to_owned(),
                prompt: "check pipeline".to_owned(),
                workspace_hint: Some("svc-order".to_owned()),
                chain_depth: 0,
            },
        );
        let timer_ctx = RunOutboxContext::for_inbound(&timer_env);
        let timer_outcome = outbox
            .finalize_run_output(&timer_ctx, Some("Pipeline green, staying silent."), 2_500)
            .expect("finalize silent timer");
        assert_eq!(timer_outcome, FinalizeRunOutcome::SilentRun);
        let silent_report = dispatcher
            .dispatch_due(&driver, 2_500)
            .await
            .expect("dispatch empty outbox");
        assert_eq!(silent_report.delivered, 0);
        assert!(channel.deliveries().is_empty());

        // 3. Conversational human Prompt without `outbox_send` -> auto-replies with final assistant text.
        let prompt_thread = ThreadKey::thread("feishu", "group-dev", "root-42");
        let prompt_env = InboundEnvelope::new(
            prompt_thread.clone(),
            ChannelPrincipal::new("user-alice").with_verified_owner(true),
            InboundKind::Prompt {
                text: "What caused the spike?".to_owned(),
                attachments: Vec::new(),
                workspace_hint: Some("svc-order".to_owned()),
                reply_policy: ReplyPolicy::Conversational,
            },
        )
        .with_external_message_id("om_prompt_42");
        let prompt_ctx = RunOutboxContext::for_inbound(&prompt_env);
        let prompt_outcome = outbox
            .finalize_run_output(
                &prompt_ctx,
                Some("Cache warm-up after deploy v2.4 caused a brief 20s spike."),
                3_000,
            )
            .expect("finalize conversational prompt");
        assert!(matches!(
            prompt_outcome,
            FinalizeRunOutcome::AutoReplied { ref record }
                if record.target.as_ref() == Some(&prompt_thread)
                    && record.level == OutboundLevel::DirectReply
                    && record.reply_to_message_id.as_deref() == Some("om_prompt_42")
        ));
        let reply_report = dispatcher
            .dispatch_due(&driver, 3_000)
            .await
            .expect("dispatch auto reply");
        assert_eq!(reply_report.delivered, 1);
        assert_eq!(channel.deliveries().len(), 1);
        assert_eq!(channel.deliveries()[0].target, prompt_thread);
        assert_eq!(
            channel.deliveries()[0].body,
            "Cache warm-up after deploy v2.4 caused a brief 20s spike."
        );

        // 4. Conversational Prompt where `OutboxSendTool` WAS called -> no duplicate auto-reply.
        let explicit_ctx = RunOutboxContext::for_inbound(&prompt_env).with_now_ms(3_800);
        let send_tool = OutboxSendTool::new(outbox.clone());
        let (_abort, signal) = AbortHandle::new();
        let tool_ctx = ToolContext::standalone(signal)
            .with_env(Environment::empty().with_extension(explicit_ctx.clone()));
        let (updates, _rx) = ToolUpdateSink::channel();
        let raw_args = pi_core::json::parse_raw_value(
            &serde_json::to_vec(&json!({
                "level": "urgent",
                "title": "Actionable finding",
                "body": "Sent explicitly via outbox_send.",
                "topic_key": "spike:v2.4"
            }))
            .unwrap(),
        )
        .unwrap();
        let tool_res = send_tool
            .execute(tool_ctx, ToolCallId::from("call-1"), raw_args, updates)
            .await
            .expect("execute outbox_send tool");
        assert!(!tool_res.is_error);

        let after_tool = outbox
            .finalize_run_output(
                &explicit_ctx,
                Some("I already notified you via outbox_send."),
                4_000,
            )
            .expect("finalize after explicit outbox_send");
        assert_eq!(
            after_tool,
            FinalizeRunOutcome::AlreadySent { explicit_count: 1 }
        );
        let explicit_report = dispatcher
            .dispatch_due(&driver, 4_000)
            .await
            .expect("dispatch explicit send");
        assert_eq!(explicit_report.delivered, 1);
        assert_eq!(channel.deliveries().len(), 2);
        assert_eq!(
            channel.deliveries()[1].body,
            "Sent explicitly via outbox_send."
        );
    }

    #[tokio::test]
    async fn quiet_hours_hold_and_merge_digests_but_deliver_urgent_and_approvals_immediately() {
        let sandbox = tempfile::tempdir().expect("create tempdir");
        let dir = PrivateDaemonDir::open(&sandbox.path().join("agent")).expect("open daemon dir");
        let store = DaemonStore::open(&dir).expect("open store");
        let pairing = PairingService::new(store.clone());
        let outbox = DurableOutbox::new(store, pairing.clone());
        let dispatcher = OutboxDispatcher::new(outbox.clone());

        let owner_dm = ThreadKey::new("feishu", "dm-owner");
        let t_config = shanghai_ms(2026, 12, 10, 22, 0);
        pairing
            .bind_owner("feishu", "owner", &owner_dm, true, t_config)
            .expect("bind owner");
        outbox
            .set_quiet_hours(
                QuietHoursConfig::new("23:00", "08:30", "Asia/Shanghai")
                    .expect("valid quiet hours"),
                t_config,
            )
            .expect("save quiet hours");

        let channel = Arc::new(ScriptedChannel::new("feishu"));
        let driver = ChannelPluginDriver::new(vec![channel.clone()]).expect("build driver");

        let t_23_30 = shanghai_ms(2026, 12, 10, 23, 30);
        let t_02_00 = shanghai_ms(2026, 12, 11, 2, 0);
        let t_08_30 = shanghai_ms(2026, 12, 11, 8, 30);

        // Two Digest items during 23:00–08:30 Asia/Shanghai are held as HeldForQuietHours.
        let digest_1 = outbox
            .enqueue(
                OutboxEnqueueRequest::to_default_owner(
                    OutboundLevel::Digest,
                    "2 flaky tests in order-checkout",
                )
                .with_title("Nightly CI")
                .with_workspace("svc-order")
                .with_topic_key("ci:nightly:flaky"),
                t_23_30,
            )
            .expect("enqueue digest 1");
        assert_eq!(digest_1.status, OutboxStatus::HeldForQuietHours);
        assert_eq!(digest_1.next_attempt_at_ms, t_08_30);

        let digest_2 = outbox
            .enqueue(
                OutboxEnqueueRequest::to_default_owner(
                    OutboundLevel::Digest,
                    "Disk usage at 72% on staging-db",
                )
                .with_title("Staging Storage")
                .with_workspace("svc-order")
                .with_topic_key("disk:staging-db"),
                t_02_00,
            )
            .expect("enqueue digest 2");
        assert_eq!(digest_2.status, OutboxStatus::HeldForQuietHours);
        assert_eq!(digest_2.next_attempt_at_ms, t_08_30);

        // Urgent and ApprovalRequest at 02:00 bypass Quiet Hours and deliver immediately.
        let urgent = outbox
            .enqueue(
                OutboxEnqueueRequest::to_default_owner(
                    OutboundLevel::Urgent,
                    "5xx error rate > 15% on prod",
                )
                .with_title("Prod Alert")
                .with_workspace("svc-order"),
                t_02_00,
            )
            .expect("enqueue urgent");
        assert_eq!(urgent.status, OutboxStatus::Pending);

        let approval = outbox
            .enqueue(
                OutboxEnqueueRequest::to_default_owner(
                    OutboundLevel::ApprovalRequest,
                    "Approve rollback to v2.3?",
                )
                .with_approval_id("appr-1")
                .with_workspace("svc-order"),
                t_02_00,
            )
            .expect("enqueue approval");
        assert_eq!(approval.status, OutboxStatus::Pending);

        let night_report = dispatcher
            .dispatch_due(&driver, t_02_00)
            .await
            .expect("dispatch at 02:00");
        assert_eq!(night_report.delivered, 2);
        assert_eq!(night_report.merged_groups, 0);
        assert_eq!(channel.deliveries().len(), 2);
        assert_eq!(channel.deliveries()[0].level, OutboundLevel::Urgent);
        assert_eq!(
            channel.deliveries()[1].level,
            OutboundLevel::ApprovalRequest
        );
        assert_eq!(
            outbox
                .get_record(&digest_1.delivery_id)
                .unwrap()
                .unwrap()
                .status,
            OutboxStatus::HeldForQuietHours
        );
        assert_eq!(
            outbox
                .get_record(&digest_2.delivery_id)
                .unwrap()
                .unwrap()
                .status,
            OutboxStatus::HeldForQuietHours
        );

        // At 08:30 Asia/Shanghai, Quiet Hours end: the two Digests merge into 1 briefing delivery.
        let morning_report = dispatcher
            .dispatch_due(&driver, t_08_30)
            .await
            .expect("dispatch at 08:30");
        assert_eq!(morning_report.merged_groups, 1);
        assert_eq!(morning_report.merged_items, 2);
        assert_eq!(morning_report.delivered, 1);
        assert_eq!(channel.deliveries().len(), 3);

        let merged_delivery = &channel.deliveries()[2];
        assert_eq!(merged_delivery.level, OutboundLevel::Digest);
        assert_eq!(merged_delivery.workspace.as_deref(), Some("svc-order"));
        assert!(merged_delivery.body.contains("Nightly CI"));
        assert!(
            merged_delivery
                .body
                .contains("2 flaky tests in order-checkout")
        );
        assert!(merged_delivery.body.contains("Staging Storage"));
        assert!(
            merged_delivery
                .body
                .contains("Disk usage at 72% on staging-db")
        );

        let d1_after = outbox.get_record(&digest_1.delivery_id).unwrap().unwrap();
        let d2_after = outbox.get_record(&digest_2.delivery_id).unwrap().unwrap();
        assert_eq!(d1_after.status, OutboxStatus::Merged);
        assert_eq!(d2_after.status, OutboxStatus::Merged);
        assert_eq!(
            d1_after.merged_into_delivery_id.as_deref(),
            Some(merged_delivery.delivery_id.as_str())
        );
        assert_eq!(
            d2_after.merged_into_delivery_id.as_deref(),
            Some(merged_delivery.delivery_id.as_str())
        );
    }

    #[tokio::test]
    async fn outbox_honors_retry_after_and_settles_local_retained_when_unpaired() {
        let sandbox = tempfile::tempdir().expect("create tempdir");
        let dir = PrivateDaemonDir::open(&sandbox.path().join("agent")).expect("open daemon dir");
        let store = DaemonStore::open(&dir).expect("open store");
        let pairing = PairingService::new(store.clone());
        let outbox = DurableOutbox::new(store, pairing.clone());
        let dispatcher =
            OutboxDispatcher::new(outbox.clone()).with_retry_policy(OutboxRetryPolicy {
                max_attempts: 3,
                base_backoff_ms: 1_000,
                max_backoff_ms: 30_000,
            });

        // 1. Unpaired default_owner_route settles directly to `OutboxStatus::LocalRetained` (never DeadLetter).
        assert_eq!(pairing.default_owner_route().expect("no route"), None);
        let unpaired_record = outbox
            .enqueue(
                OutboxEnqueueRequest::to_default_owner(
                    OutboundLevel::Urgent,
                    "Local disk check needs review",
                ),
                10_000,
            )
            .expect("enqueue while unpaired");
        assert_eq!(unpaired_record.status, OutboxStatus::LocalRetained);
        assert_eq!(unpaired_record.target, None);

        let unpaired_conversational_ctx =
            RunOutboxContext::conversational(ThreadKey::new("unregistered-channel", "conv-1"))
                .with_target(OutboxTarget::DefaultOwner);
        let unpaired_auto = outbox
            .finalize_run_output(&unpaired_conversational_ctx, Some("Local summary"), 10_100)
            .expect("finalize while unpaired");
        assert!(matches!(
            unpaired_auto,
            FinalizeRunOutcome::AutoReplied { ref record }
                if record.status == OutboxStatus::LocalRetained
        ));

        // Explicit route whose channel plugin is not loaded in driver also settles to LocalRetained.
        let missing_channel_rec = outbox
            .enqueue(
                OutboxEnqueueRequest::to_thread(
                    ThreadKey::new("unloaded-im", "dm-1"),
                    OutboundLevel::Urgent,
                    "No channel loaded",
                ),
                10_200,
            )
            .expect("enqueue for unloaded channel");
        assert_eq!(missing_channel_rec.status, OutboxStatus::Pending);

        let channel = Arc::new(ScriptedChannel::new("feishu"));
        let driver = ChannelPluginDriver::new(vec![channel.clone()]).expect("build driver");

        let missing_report = dispatcher
            .dispatch_due(&driver, 10_200)
            .await
            .expect("dispatch missing channel");
        assert_eq!(missing_report.local_retained, 1);
        assert_eq!(missing_report.dead_lettered, 0);
        assert_eq!(
            outbox
                .get_record(&missing_channel_rec.delivery_id)
                .unwrap()
                .unwrap()
                .status,
            OutboxStatus::LocalRetained
        );

        // 2. Pair owner on `feishu` and verify `Retryable { retry_after_ms: Some(5000) }` schedules `now + 5000`.
        let owner_dm = ThreadKey::new("feishu", "dm-owner");
        pairing
            .bind_owner("feishu", "owner", &owner_dm, true, 20_000)
            .expect("bind owner");

        channel.push_outcome(Err(ChannelDeliveryError::Retryable {
            message: "429 Too Many Requests".to_owned(),
            retry_after_ms: Some(5_000),
        }));

        let retry_item = outbox
            .enqueue(
                OutboxEnqueueRequest::to_default_owner(
                    OutboundLevel::Urgent,
                    "Deploy verification failed",
                ),
                20_000,
            )
            .expect("enqueue retry item");
        assert_eq!(retry_item.status, OutboxStatus::Pending);

        let first_attempt = dispatcher
            .dispatch_due(&driver, 20_000)
            .await
            .expect("first dispatch hits 429");
        assert_eq!(first_attempt.retried, 1);
        assert_eq!(first_attempt.delivered, 0);

        let after_429 = outbox.get_record(&retry_item.delivery_id).unwrap().unwrap();
        assert_eq!(after_429.status, OutboxStatus::Pending);
        assert_eq!(after_429.attempt_count, 1);
        assert_eq!(after_429.next_attempt_at_ms, 25_000);

        // Before `now + 5000`, item is not yet due.
        let early_dispatch = dispatcher
            .dispatch_due(&driver, 24_999)
            .await
            .expect("early dispatch");
        assert_eq!(early_dispatch.delivered, 0);
        assert_eq!(early_dispatch.retried, 0);

        // At `now + 5000`, item retries and delivers cleanly.
        let due_dispatch = dispatcher
            .dispatch_due(&driver, 25_000)
            .await
            .expect("due dispatch");
        assert_eq!(due_dispatch.delivered, 1);
        let delivered = outbox.get_record(&retry_item.delivery_id).unwrap().unwrap();
        assert_eq!(delivered.status, OutboxStatus::Delivered);
        assert_eq!(delivered.attempt_count, 2);
        assert_eq!(
            delivered.external_message_id.as_deref(),
            Some("feishu:msg-1")
        );

        // 3. Retryable without `retry_after_ms` uses exponential backoff (1s, 2s) and settles to DeadLetter at max_attempts (3).
        channel.push_outcome(Err(ChannelDeliveryError::retryable("net timeout 1", None)));
        channel.push_outcome(Err(ChannelDeliveryError::retryable("net timeout 2", None)));
        channel.push_outcome(Err(ChannelDeliveryError::retryable("net timeout 3", None)));

        let doomed = outbox
            .enqueue(
                OutboxEnqueueRequest::to_default_owner(OutboundLevel::Urgent, "Doomed delivery"),
                30_000,
            )
            .expect("enqueue doomed");
        dispatcher.dispatch_due(&driver, 30_000).await.unwrap();
        let attempt_1 = outbox.get_record(&doomed.delivery_id).unwrap().unwrap();
        assert_eq!(attempt_1.status, OutboxStatus::Pending);
        assert_eq!(attempt_1.next_attempt_at_ms, 31_000);

        dispatcher.dispatch_due(&driver, 31_000).await.unwrap();
        let attempt_2 = outbox.get_record(&doomed.delivery_id).unwrap().unwrap();
        assert_eq!(attempt_2.status, OutboxStatus::Pending);
        assert_eq!(attempt_2.next_attempt_at_ms, 33_000);

        let exhausted_report = dispatcher.dispatch_due(&driver, 33_000).await.unwrap();
        assert_eq!(exhausted_report.dead_lettered, 1);
        let dead = outbox.get_record(&doomed.delivery_id).unwrap().unwrap();
        assert_eq!(dead.status, OutboxStatus::DeadLetter);
        assert_eq!(dead.attempt_count, 3);
    }

    #[test]
    fn recent_notifications_prompt_includes_checkpoint_and_caps_under_3500_bytes_truncating_oldest_first()
     {
        let sandbox = tempfile::tempdir().expect("create tempdir");
        let dir = PrivateDaemonDir::open(&sandbox.path().join("agent")).expect("open daemon dir");
        let store = DaemonStore::open(&dir).expect("open store");
        let pairing = PairingService::new(store.clone());
        let outbox = DurableOutbox::new(store, pairing);

        let now_ms = 1_750_000_000_000_i64;
        let since_ms = now_ms - NOTIFICATION_LEDGER_WINDOW_MS;

        assert_eq!(
            outbox.recent_notifications_prompt(Some("svc-order"), since_ms),
            None
        );

        outbox
            .save_task_checkpoint(&TaskCheckpoint::for_workspace(
                "svc-order",
                "Triggered canary rollout v2.4.1 on staging.",
                Some("canary error rate < 0.1% after 15m soak".to_owned()),
                now_ms - 60_000,
            ))
            .expect("save task checkpoint");

        // Expired (>48h old) notification must be excluded.
        outbox
            .enqueue(
                OutboxEnqueueRequest::to_default_owner(
                    OutboundLevel::Urgent,
                    "Ancient incident from 3 days ago",
                )
                .with_workspace("svc-order")
                .with_topic_key("ancient-incident"),
                since_ms - 1_000,
            )
            .expect("enqueue expired notification");

        // Enqueue 40 verbose notifications across the last 48h to exceed 3,500 bytes.
        for idx in 0..40_i64 {
            outbox
                .enqueue(
                    OutboxEnqueueRequest::to_default_owner(
                        if idx % 2 == 0 {
                            OutboundLevel::Digest
                        } else {
                            OutboundLevel::Urgent
                        },
                        format!(
                            "Detailed diagnostic finding #{idx:02} 🚨 支付网关延迟异常: upstream payment latency p99 remained elevated across shard-{} during soak check.",
                            idx % 4
                        ),
                    )
                    .with_title(format!("Finding #{idx:02}"))
                    .with_workspace("svc-order")
                    .with_topic_key(format!("topic-entry-{idx:02}")),
                    since_ms + (idx + 1) * 60_000,
                )
                .expect("enqueue recent notification");
        }

        let prompt = outbox
            .recent_notifications_prompt(Some("svc-order"), since_ms)
            .expect("non-empty anti-nag prompt");
        assert!(
            prompt.len() < MAX_RECENT_NOTIFICATIONS_PROMPT_BYTES,
            "recent_notifications_prompt must stay strictly < 3500 bytes, got {}",
            prompt.len()
        );
        assert!(prompt.contains("Triggered canary rollout v2.4.1 on staging."));
        assert!(prompt.contains("canary error rate < 0.1% after 15m soak"));
        assert!(!prompt.contains("ancient-incident"));
        // Newest entries preserved while oldest entries truncated first.
        assert!(
            prompt.contains("topic-entry-39"),
            "newest notification must be retained: {prompt}"
        );
        assert!(
            !prompt.contains("topic-entry-00"),
            "oldest notification must be truncated first when over 3,500-byte cap: {prompt}"
        );
    }

    struct SlowBarrierChannel {
        channel_id: &'static str,
        entered: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
        invocations: AtomicUsize,
        abort_first: std::sync::atomic::AtomicBool,
    }

    impl SlowBarrierChannel {
        fn new(channel_id: &'static str, abort_first: bool) -> Self {
            Self {
                channel_id,
                entered: Arc::new(tokio::sync::Notify::new()),
                release: Arc::new(tokio::sync::Notify::new()),
                invocations: AtomicUsize::new(0),
                abort_first: std::sync::atomic::AtomicBool::new(abort_first),
            }
        }
    }

    #[async_trait]
    impl ChannelPlugin for SlowBarrierChannel {
        type Options = ();

        fn channel_id(&self) -> &str {
            self.channel_id
        }

        async fn deliver(
            &self,
            _item: OutboundDelivery,
            _signal: AbortSignal,
        ) -> Result<OutboundReceipt, ChannelDeliveryError> {
            let call_num = self.invocations.fetch_add(1, Ordering::SeqCst) + 1;
            if self.abort_first.swap(false, Ordering::SeqCst) {
                return Err(ChannelDeliveryError::Aborted);
            }
            let release_wait = self.release.notified();
            tokio::pin!(release_wait);
            release_wait.as_mut().enable();
            self.entered.notify_waiters();
            release_wait.await;
            Ok(OutboundReceipt::with_message_id(format!(
                "{}:slow-{call_num}",
                self.channel_id
            )))
        }
    }

    #[tokio::test]
    async fn concurrent_dispatch_due_never_double_delivers_slow_pending_item_and_restores_aborted()
    {
        let sandbox = tempfile::tempdir().expect("create tempdir");
        let dir = PrivateDaemonDir::open(&sandbox.path().join("agent")).expect("open daemon dir");
        let store = DaemonStore::open(&dir).expect("open store");
        let pairing = PairingService::new(store.clone());
        let outbox = DurableOutbox::new(store, pairing.clone());

        let owner_dm = ThreadKey::new("feishu", "dm-owner");
        pairing
            .bind_owner("feishu", "owner", &owner_dm, true, 1_000)
            .expect("bind owner");

        let slow_channel = Arc::new(SlowBarrierChannel::new("feishu", true));
        let driver = Arc::new(
            ChannelPluginDriver::new(vec![slow_channel.clone()]).expect("build slow driver"),
        );

        let item = outbox
            .enqueue(
                OutboxEnqueueRequest::to_default_owner(
                    OutboundLevel::Urgent,
                    "Single delivery only",
                ),
                10_000,
            )
            .expect("enqueue item");

        // 1. `ChannelDeliveryError::Aborted` restores item to `Pending` at `now_ms` with `attempt_count == 0`.
        let aborted_report = outbox
            .dispatch_due(&driver, 10_500)
            .await
            .expect("aborted dispatch");
        assert_eq!(aborted_report.delivered, 0);
        let after_abort = outbox.get_record(&item.delivery_id).unwrap().unwrap();
        assert_eq!(after_abort.status, OutboxStatus::Pending);
        assert_eq!(after_abort.attempt_count, 0);
        assert_eq!(after_abort.next_attempt_at_ms, 10_500);

        // 2. Two concurrent `dispatch_due` calls while `deliver` is suspended across `.await`
        //    must claim and deliver the item strictly ONCE.
        let entered_wait = slow_channel.entered.notified();
        tokio::pin!(entered_wait);
        entered_wait.as_mut().enable();

        let dispatcher_a = OutboxDispatcher::new(outbox.clone());
        let driver_a = Arc::clone(&driver);
        let handle_a =
            tokio::spawn(async move { dispatcher_a.dispatch_due(&driver_a, 11_000).await });

        entered_wait.await;

        let dispatcher_b = OutboxDispatcher::new(outbox.clone());
        let report_b = dispatcher_b
            .dispatch_due(&driver, 11_000)
            .await
            .expect("concurrent second dispatch_due");
        assert_eq!(
            report_b.delivered, 0,
            "concurrent dispatch_due must not double-deliver leased in-flight item"
        );

        slow_channel.release.notify_waiters();
        let report_a = handle_a
            .await
            .expect("join first dispatch_due")
            .expect("first dispatch_due result");
        assert_eq!(report_a.delivered, 1);

        // Total invocations: 1 aborted + 1 delivered = 2 (never 3).
        assert_eq!(slow_channel.invocations.load(Ordering::SeqCst), 2);
        let settled = outbox.get_record(&item.delivery_id).unwrap().unwrap();
        assert_eq!(settled.status, OutboxStatus::Delivered);
        assert_eq!(settled.attempt_count, 1);
    }

    #[tokio::test]
    async fn dead_lettered_items_are_evicted_from_notification_log_so_re_alerts_are_not_suppressed()
    {
        let sandbox = tempfile::tempdir().expect("create tempdir");
        let dir = PrivateDaemonDir::open(&sandbox.path().join("agent")).expect("open daemon dir");
        let store = DaemonStore::open(&dir).expect("open store");
        let pairing = PairingService::new(store.clone());
        let outbox = DurableOutbox::new(store, pairing.clone());
        let dispatcher =
            OutboxDispatcher::new(outbox.clone()).with_retry_policy(OutboxRetryPolicy {
                max_attempts: 2,
                base_backoff_ms: 1_000,
                max_backoff_ms: 10_000,
            });

        let owner_dm = ThreadKey::new("feishu", "dm-owner");
        pairing
            .bind_owner("feishu", "owner", &owner_dm, true, 1_000)
            .expect("bind owner");

        let channel = Arc::new(ScriptedChannel::new("feishu"));
        let driver = ChannelPluginDriver::new(vec![channel.clone()]).expect("build driver");

        let perm_item = outbox
            .enqueue(
                OutboxEnqueueRequest::to_default_owner(OutboundLevel::Urgent, "Primary DB down")
                    .with_workspace("svc-order")
                    .with_topic_key("db:primary-down"),
                5_000,
            )
            .expect("enqueue permanent-fail item");
        let retry_item = outbox
            .enqueue(
                OutboxEnqueueRequest::to_default_owner(OutboundLevel::Urgent, "Redis cluster down")
                    .with_workspace("svc-order")
                    .with_topic_key("redis:cluster-down"),
                5_100,
            )
            .expect("enqueue retry-exhaust item");

        // While queued/pending, anti-nag ledger sees both topics.
        let initial_prompt = outbox
            .recent_notifications_prompt(Some("svc-order"), 0)
            .expect("queued items initially visible");
        assert!(initial_prompt.contains("db:primary-down"));
        assert!(initial_prompt.contains("redis:cluster-down"));

        // Item 1 fails permanently; Item 2 fails retryably twice and hits `max_attempts = 2` -> DeadLetter.
        channel.push_outcome(Err(ChannelDeliveryError::permanent("bot kicked from chat")));
        channel.push_outcome(Err(ChannelDeliveryError::retryable(
            "503 gateway",
            Some(500),
        )));
        channel.push_outcome(Err(ChannelDeliveryError::retryable(
            "503 gateway",
            Some(500),
        )));

        let r1 = dispatcher.dispatch_due(&driver, 5_100).await.unwrap();
        assert_eq!(r1.dead_lettered, 1);
        assert_eq!(r1.retried, 1);

        let r2 = dispatcher.dispatch_due(&driver, 5_600).await.unwrap();
        assert_eq!(r2.dead_lettered, 1);

        assert_eq!(
            outbox
                .get_record(&perm_item.delivery_id)
                .unwrap()
                .unwrap()
                .status,
            OutboxStatus::DeadLetter
        );
        assert_eq!(
            outbox
                .get_record(&retry_item.delivery_id)
                .unwrap()
                .unwrap()
                .status,
            OutboxStatus::DeadLetter
        );

        // Once dead-lettered (never delivered to owner), neither topic may remain in the 48h anti-nag prompt.
        assert_eq!(
            outbox.recent_notifications_prompt(Some("svc-order"), 0),
            None,
            "dead-lettered notifications must be evicted from notification_log"
        );
    }

    #[test]
    fn outbox_persists_and_roundtrips_outbound_attachments() {
        use pi_plugin::channel::{OutboundAttachment, OutboundAttachmentKind};

        let sandbox = tempfile::tempdir().expect("create tempdir");
        let dir = PrivateDaemonDir::open(&sandbox.path().join("agent")).expect("open daemon dir");
        let store = DaemonStore::open(&dir).expect("open store");
        let pairing = PairingService::new(store.clone());
        let outbox = DurableOutbox::new(store, pairing.clone());

        let owner_dm = ThreadKey::new("local-webhook", "owner-dm");
        pairing
            .bind_owner("local-webhook", "owner", &owner_dm, true, 1_000)
            .expect("bind owner");

        let attachments = vec![
            OutboundAttachment {
                name: "diagram.png".to_owned(),
                path: "/tmp/diagram.png".to_owned(),
                mime_type: Some("image/png".to_owned()),
                kind: OutboundAttachmentKind::Image,
            },
            OutboundAttachment {
                name: "trace.log".to_owned(),
                path: "/tmp/trace.log".to_owned(),
                mime_type: Some("text/plain".to_owned()),
                kind: OutboundAttachmentKind::File,
            },
        ];

        let delivery = OutboundDelivery::new(
            "del-attach-1",
            owner_dm.clone(),
            OutboundLevel::DirectReply,
            "See attached diagram and trace.",
        )
        .with_reply_to_message_id("msg-origin-1")
        .with_attachments(attachments.clone());

        let req = OutboxEnqueueRequest::from(delivery.clone());
        assert_eq!(req.attachments, attachments);

        let enqueued = outbox
            .enqueue(
                OutboxEnqueueRequest::to_thread(
                    owner_dm,
                    OutboundLevel::DirectReply,
                    "See attached diagram and trace.",
                )
                .with_delivery_id("del-attach-1")
                .with_reply_to_message_id("msg-origin-1")
                .with_attachments(attachments.clone()),
                2_000,
            )
            .expect("enqueue with attachments");
        assert_eq!(enqueued.attachments, attachments);

        let reloaded = outbox
            .get_record("del-attach-1")
            .expect("get_record")
            .expect("record exists");
        assert_eq!(reloaded.attachments, attachments);
        assert_eq!(reloaded.to_outbound_delivery(), Some(delivery));
    }
}
