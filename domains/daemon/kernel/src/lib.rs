#![forbid(unsafe_code)]

//! Domain-neutral single-owner Always-On daemon kernel (`pi-daemon-kernel`).
//!
//! Owns the `0700`/`0600` private state directory guard, bundled SQLite WAL state store,
//! 6-digit owner pairing registry, durable event inbox, timers, reported memory & task
//! checkpoints, unattended permissions & approval gate, durable outbox (Silent Runs, Quiet
//! Hours, anti-nag ledger), host outbox/thread tools, daemon runtime engine, IPC, supervisor,
//! and the built-in loopback `local-webhook` reference channel.

pub mod inbox;
pub mod memory;
pub mod outbox;
pub mod permissions;
pub mod runtime;
pub mod storage;
pub mod timers;

// Compatibility module aliases matching `crates/pi-daemon/src/lib.rs`
pub use inbox::pairing;
pub use outbox::tools;
pub use permissions as approval_gate;
pub use runtime as engine;
pub use runtime::ipc;
pub use runtime::supervisor;
pub use runtime::webhook_channel;
pub use storage as store;
pub use storage::fs_guard;

use std::path::PathBuf;

pub use inbox::{
    AdmitOutcome, DEDUPE_TTL_MS, DEFAULT_ALERT_COALESCE_WINDOW_MS, DurableInbox, InboxClaim,
    pairing::{AccessProfile, MAX_PAIRING_CODE_ATTEMPTS, PAIRING_CODE_TTL_MS, PairingService},
};
pub use memory::*;
pub use outbox::{
    DispatchReport, DurableOutbox, FinalizeRunOutcome, OutboxDispatcher, OutboxEnqueueRequest,
    OutboxRecord, OutboxRetryPolicy, OutboxStatus, OutboxTarget, QuietHoursConfig,
    RunOutboxContext,
    tools::{
        CHANNEL_THREAD_CONTEXT_TOOL_NAME, ChannelThreadContextTool, MAX_OUTBOUND_ATTACHMENTS,
        MAX_OUTBOUND_FILE_BYTES, MAX_OUTBOUND_IMAGE_BYTES, OUTBOX_SEND_TOOL_NAME,
        OutboxAttachmentRef, OutboxSendTool, channel_thread_context_tool, outbox_send_tool,
        validate_outbound_attachment_path,
    },
};
pub use permissions::{
    APPROVAL_GATE_PLUGIN_ID, ApprovalGatePlugin, ApprovalGrant, ApprovalResolution,
    ApprovalService, ApprovalStatus, ApprovalStore, DEFAULT_APPROVAL_GRANT_TTL_MS,
    DEFAULT_PENDING_APPROVAL_TTL_MS, DEFAULT_SESSION_APPROVAL_GRANT_TTL_MS, InlineApprovalDecision,
    InlineApprovalRequest, InlineApprover, InlineApproverGuard, OwnerPermissionMode,
    PendingApproval, PermissionConfig, PermissionRule, PermissionRuleCounts, PermissionRuleSet,
    PolicyDecision, RiskClassifier, RulePersister, SESSION_TOOL_WILDCARD_HASH, UnattendedPolicy,
    canonical_args_hash, canonical_json_string, detect_builtin_high_risk,
    is_safe_readonly_shell_command, resume_prompt_for_approval_resolution, suggest_allow_rule,
};
pub use runtime::{
    BoundDaemonEngine, ChannelFactoryReloadFn, DaemonEngine, DaemonEngineOptions,
    DaemonSessionHost, HostClaimOutcome, LiveEventSink, PermissionModeProbe, PermissionRulesProbe,
    SpawnedDaemonEngine, WebhookAddrProbe,
    ipc::{
        DaemonDreamReport, DaemonHandoffReport, DaemonIpcClient, DaemonLiveEvent, DaemonPairReport,
        DaemonReloadReport, DaemonSessionEventStream, DaemonSessionSnapshot, DaemonSessionSummary,
        DaemonStatusReport, DaemonSteerReport, DaemonWorktreeInfo, InboxQueueCounts, IpcRequest,
        IpcResponse, OutboxStatusCounts, OwnerPairingEntry, SessionLeaseRelease,
    },
    supervisor::{
        DEFAULT_HEALTHY_RESET_WINDOW, EXIT_ALREADY_RUNNING, EXIT_FATAL_STORAGE, EXIT_INSECURE_PATH,
        EXIT_INVALID_INPUT, SupervisorOptions, WorkerExit, exit_code_for_daemon_error,
        run_supervisor, run_supervisor_with_options,
    },
    webhook_channel::{
        LOCAL_WEBHOOK_CHANNEL_ID, LocalWebhookChannelPlugin, LocalWebhookOptions,
        WebhookInboundRequest,
    },
};
pub use storage::{DaemonStore, PrivateDaemonDir, SCHEMA_VERSION};
pub use timers::{
    DueTimerJob, DueTimerSource, FOLLOW_UP_DEPTH_METADATA_KEY, GlobalTimerTicker, TIMER_CHANNEL_ID,
    TIMER_PRINCIPAL_ID, TimerJobLease, TimerRunOutcome, TimerTickReport,
    apply_chain_depth_to_environment, effective_chain_depth_for_claim, timer_dedupe_key,
};

/// Errors produced by `pi-daemon-kernel` filesystem guards, SQLite persistence, pairing, and queues.
#[derive(Debug, thiserror::Error)]
pub enum DaemonError {
    #[error("daemon is already running (lock held at {lock_path})")]
    AlreadyRunning { lock_path: PathBuf },
    #[error("insecure daemon state path: {0}")]
    InsecurePath(String),
    #[error("fatal daemon storage failure: {0}")]
    FatalStorage(String),
    #[error("transient daemon storage failure: {0}")]
    TransientStorage(String),
    #[error("invalid daemon input: {0}")]
    InvalidInput(String),
    #[error("daemon I/O error: {0}")]
    Io(#[from] std::io::Error),
}

impl DaemonError {
    pub fn is_already_running(&self) -> bool {
        matches!(self, Self::AlreadyRunning { .. })
    }

    pub fn is_fatal_storage(&self) -> bool {
        matches!(self, Self::FatalStorage(_))
    }

    pub fn is_transient_storage(&self) -> bool {
        matches!(self, Self::TransientStorage(_))
    }
}
