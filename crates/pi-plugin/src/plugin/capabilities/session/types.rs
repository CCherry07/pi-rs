use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

use pi_core::session::SharedSessionRecord;

use super::super::{PluginContextHandle, PluginContextResult};
use crate::{
    CustomMessageContent, CustomMessageInput, Message, ModelSelection, ThinkingLevel, Usage,
};

/// Stable identity for one independently running session launched from a
/// plugin context.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct IsolatedSessionId(String);

impl IsolatedSessionId {
    #[doc(hidden)]
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Stable identity for one turn inside a managed isolated session.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct IsolatedSessionTurnId(String);

impl IsolatedSessionTurnId {
    #[doc(hidden)]
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Where a message was accepted by a managed isolated session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IsolatedMessageDelivery {
    /// The message was queued for the active turn's next safe steering point.
    Steer,
    /// The session was idle, so the message was retained for its next turn.
    Mailbox,
}

/// Receipt for a message sent to a managed isolated session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IsolatedMessageReceipt {
    pub accepted_as: IsolatedMessageDelivery,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<IsolatedSessionTurnId>,
}

/// Host receipt for a follow-up submitted to a managed isolated session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IsolatedFollowUpReceipt {
    pub turn_id: IsolatedSessionTurnId,
    /// True when the target was idle and the follow-up started a new turn.
    /// False means it joined the active turn's durable follow-up queue.
    pub started: bool,
}

/// Input for a session that runs independently of the caller's current
/// [`crate::SessionContext`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IsolatedSessionRequest {
    pub input: CustomMessageContent,
    #[serde(default)]
    pub options: IsolatedSessionOptions,
}

/// A single tool-free provider completion requested by a plugin.
///
/// It deliberately does not alter the parent transcript or emit Agent
/// lifecycle events. An omitted model uses the active session model; provider
/// credentials are still resolved at request time. An omitted thinking level
/// inherits the session's current selection.
#[derive(Debug, Clone, PartialEq)]
pub struct DirectCompletionRequest {
    pub system_prompt: String,
    pub messages: Vec<Message>,
    pub model: Option<ModelSelection>,
    pub thinking_level: Option<ThinkingLevel>,
    pub max_output_tokens: Option<u64>,
}

/// Transient execution provenance, set by the host rather than inferred from
/// prompts, paths, or the persisted session's parent pointer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SessionExecutionOrigin {
    #[default]
    User,
    Subagent,
}

/// Token and retention policy for private, in-place context compaction.
/// Policy is supplied by the caller; the runtime owns safe cut points and the
/// detached, tool-free summarization request. The first Agent request is never
/// compacted, preserving the inherited prompt-cache prefix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EphemeralCompactionOptions {
    pub threshold_tokens: u64,
    pub retained_head_messages: usize,
    pub retained_tail_messages: usize,
    pub retained_tail_tokens: u64,
    pub max_summary_tokens: u64,
    /// Optional caller-supplied summarization instructions overriding the
    /// runtime's default factual handoff prompt (e.g. structured section template).
    pub summary_instructions: Option<String>,
    /// Consecutive ineffective or failed compaction attempts before stopping
    /// further summary calls in this ephemeral run (default: 2).
    pub max_ineffective_attempts: u8,
    /// When true, summary API or incomplete-summary errors retain the original
    /// uncompacted context and continue the ephemeral run instead of failing it.
    pub fail_open_on_summary_error: bool,
}

impl Default for EphemeralCompactionOptions {
    fn default() -> Self {
        Self {
            threshold_tokens: 64_000,
            retained_head_messages: 2,
            retained_tail_messages: 8,
            retained_tail_tokens: 10_000,
            max_summary_tokens: 4_000,
            summary_instructions: None,
            max_ineffective_attempts: 2,
            fail_open_on_summary_error: false,
        }
    }
}

/// One bounded, in-memory tool loop using the calling generation's providers.
/// Executable tools must be a subset of the parent's active tools; advertised
/// schemas stay intact. History may be copied but never mutates the parent.
/// Parent hooks, UI and nested-session capabilities are not inherited.
#[derive(Clone)]
pub struct EphemeralSessionRequest {
    /// None inherits the parent's effective (already assembled) prompt.
    pub system_prompt: Option<String>,
    /// Diagnostic label for denied tool calls; not an authorization signal.
    pub origin: String,
    pub inherit_history: bool,
    /// Optional bounded replay: summarize older text, retaining a balanced
    /// tail of at least this many structured messages. None replays verbatim.
    pub history_tail: Option<usize>,
    pub messages: Vec<Message>,
    /// Execution allowlist, not a replacement for advertised tool definitions.
    pub tools: Vec<String>,
    /// Invocation-private [`crate::Plugin`] instances. The ordinary Agent
    /// driver awaits interested plugins in this vector's order; there is no
    /// separate allowlist of hook kinds.
    ///
    /// # Hooks emitted by the private Agent
    ///
    /// | Hook(s) | Behavior |
    /// | --- | --- |
    /// | `before_agent_start` | Patch the system prompt or append input messages. |
    /// | `agent_start`, `agent_end` | Observe the start/end of one Agent run. |
    /// | `turn_start`, `turn_end` | Observe each model-response/tool-processing turn. |
    /// | `context` | Patch the messages the Agent is about to send to the model. |
    /// | `message_start`, `message_update`, `message_end` | Observe messages/assistant streaming; `message_end` may replace a message with one of the same role. |
    /// | `tool_call` | Patch validated arguments or block a tool call before execution. Hook replacements are not revalidated, matching Pi. |
    /// | `tool_result` | Inspect or patch a tool's result after execution. |
    /// | `tool_execution_start`, `tool_execution_update`, `tool_execution_end` | Observe tool dispatch/progress/completion without patching the result. |
    ///
    /// Hooks follow actual events, not a mandatory checklist. `message_update`
    /// requires assistant stream events; `tool_execution_update` requires tool
    /// progress. `tool_call` runs after argument preparation and validation.
    /// `tool_result` is skipped when a call is rejected before execution, e.g.
    /// by the execution allowlist, invalid arguments, or a blocking hook.
    ///
    /// # Entry-point boundaries
    ///
    /// - `input` and `agent_settled` may be declared but are not emitted: this
    ///   entry bypasses product input and session-settled orchestration.
    /// - `Plugin` lifecycle hooks (`session_*`) are not attached here;
    ///   the private Agent has no managed session or session log.
    /// - `register()` is not called. Tools/commands come from the immutable
    ///   pinned generation; duplicate private plugin IDs fail before a provider
    ///   request. Parent Agent hooks are not inherited. Provider hooks are
    ///   reused from that generation, not supplied through this field.
    /// - Callback contexts expose event data, `run_id`, `env()`, and cancellation,
    ///   but their `session`, `models`, and `ui` capabilities are unavailable.
    ///   Prompt/context patches affect only the private Agent.
    ///
    /// Cancellation, timeout, or dropping the run future may bypass terminal
    /// hooks such as `agent_end`. Cancellation and timeout return the completed,
    /// tool-balanced message prefix; an in-flight partial tool group is omitted.
    /// Use plugin-owned `Drop`/RAII for cleanup, not an end callback alone.
    /// Construct fresh stateful instances per execution: cloning this request
    /// clones the plugin Arcs, not their underlying state.
    pub plugins: Vec<Arc<dyn crate::Plugin>>,
    /// None inherits the parent model. Selecting a different model starts with
    /// thinking off and without the parent's token-budget overrides unless
    /// `thinking_level` explicitly selects a level for this run.
    pub model: Option<ModelSelection>,
    pub thinking_level: Option<ThinkingLevel>,
    pub max_tool_iterations: usize,
    pub max_input_tokens: Option<u64>,
    /// None disables automatic compaction. No summary, compaction record or
    /// compressor state is ever written to the parent session.
    pub compaction: Option<EphemeralCompactionOptions>,
    pub timeout: std::time::Duration,
}

impl std::fmt::Debug for EphemeralSessionRequest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("EphemeralSessionRequest")
            .field("system_prompt", &self.system_prompt)
            .field("origin", &self.origin)
            .field("inherit_history", &self.inherit_history)
            .field("history_tail", &self.history_tail)
            .field("messages", &self.messages)
            .field("tools", &self.tools)
            .field(
                "plugins",
                &self
                    .plugins
                    .iter()
                    .map(|plugin| plugin.id())
                    .collect::<Vec<_>>(),
            )
            .field("model", &self.model)
            .field("thinking_level", &self.thinking_level)
            .field("max_tool_iterations", &self.max_tool_iterations)
            .field("max_input_tokens", &self.max_input_tokens)
            .field("compaction", &self.compaction)
            .field("timeout", &self.timeout)
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EphemeralSessionStatus {
    Completed,
    Aborted,
    TimedOut,
    Failed(String),
}

#[derive(Debug, Clone)]
pub struct EphemeralSessionOutcome {
    pub messages: Vec<Message>,
    pub status: EphemeralSessionStatus,
    /// All completed provider usage billed by this private run, including
    /// detached compaction calls whose messages are not returned.
    pub usage: Usage,
    /// Completed private provider calls represented by this outcome. Detached
    /// compaction calls are included even though their messages are omitted.
    pub api_calls: u64,
}

/// History initialization for an independently running session.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum IsolatedContextMode {
    #[default]
    Fresh,
    /// Copy the caller's effective branch, excluding its active tool batch.
    /// The caller must have persisted its first assistant response.
    /// Subsequent messages are independent; filesystem state is not copied.
    Fork,
}

/// A stable point in the calling session's immutable branch. The host captures
/// it before the active tool batch; it contains no messages or executable state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IsolatedForkPoint {
    pub parent_session_id: String,
    pub parent_entry_id: String,
}

/// Initial runtime selections for an isolated session.
///
/// Omitted model, thinking and tools inherit the calling session's selections.
/// Context defaults to fresh. `Some(Vec::new())` starts with no active tools.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IsolatedSessionOptions {
    #[serde(default)]
    pub context: IsolatedContextMode,
    /// Limit Fork context to the most recent user-originated turns. `None`
    /// keeps the complete effective branch. Only valid with Fork.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fork_turns: Option<usize>,
    /// Pin a fork to a previously captured point instead of the live branch.
    /// Only valid with Fork and only for the calling session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fork_point: Option<IsolatedForkPoint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_tools: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<ModelSelection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_level: Option<ThinkingLevel>,
}

impl IsolatedSessionRequest {
    pub fn new(input: CustomMessageContent) -> Self {
        Self {
            input,
            options: IsolatedSessionOptions::default(),
        }
    }

    pub fn options(mut self, options: IsolatedSessionOptions) -> Self {
        self.options = options;
        self
    }
}

/// Terminal result of an independently running session.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IsolatedSessionOutcome {
    pub session_id: String,
    pub messages: Vec<Message>,
    pub aborted: bool,
    /// All usage billed to the isolated session, including metered tools,
    /// compaction, and usage attributed by nested managed children.
    #[serde(default)]
    pub usage: Usage,
}

/// Generation-bound control handle for one independently running session.
///
/// The launched session is owned by the product session manager. This handle
/// deliberately exposes no concrete `AgentSession` or `PiSession` value.
#[derive(Clone)]
pub struct IsolatedSessionHandle {
    id: IsolatedSessionId,
    context: PluginContextHandle,
}

impl IsolatedSessionHandle {
    pub(super) fn new(id: IsolatedSessionId, context: PluginContextHandle) -> Self {
        Self { id, context }
    }

    pub fn id(&self) -> &IsolatedSessionId {
        &self.id
    }

    pub async fn wait(&self) -> PluginContextResult<IsolatedSessionOutcome> {
        let access = self.context.access()?;
        access
            .wait_for_isolated_session(self.context.scope(), self.id.clone())
            .await
    }

    /// Returns a handle for the initial turn started with this session.
    pub fn initial_turn(&self) -> IsolatedSessionTurnHandle {
        IsolatedSessionTurnHandle::new(
            self.id.clone(),
            IsolatedSessionTurnId::new(self.id.as_str()),
            self.context.clone(),
        )
    }

    /// Delivers information without starting a model turn.
    ///
    /// Active sessions receive a durable steering message; idle sessions retain
    /// it in their next-turn mailbox.
    pub fn send_message(
        &self,
        content: CustomMessageContent,
    ) -> PluginContextResult<IsolatedMessageReceipt> {
        self.context.access()?.send_to_isolated_session(
            self.context.scope(),
            self.id.clone(),
            content,
        )
    }

    /// Delivers a typed custom message without starting a model turn,
    /// preserving custom type and projection details in the child transcript.
    pub fn send_custom_message(
        &self,
        message: CustomMessageInput,
    ) -> PluginContextResult<IsolatedMessageReceipt> {
        self.context.access()?.send_custom_to_isolated_session(
            self.context.scope(),
            self.id.clone(),
            message,
        )
    }

    /// Adds work to the active turn or starts a new turn when the session is idle.
    pub async fn follow_up(
        &self,
        content: CustomMessageContent,
    ) -> PluginContextResult<IsolatedFollowUp> {
        let receipt = self
            .context
            .access()?
            .follow_up_isolated_session(self.context.scope(), self.id.clone(), content)
            .await?;
        let turn = IsolatedSessionTurnHandle::new(
            self.id.clone(),
            receipt.turn_id.clone(),
            self.context.clone(),
        );
        Ok(IsolatedFollowUp { receipt, turn })
    }

    pub fn abort(&self) -> PluginContextResult<()> {
        self.context
            .access()?
            .abort_isolated_session(self.context.scope(), self.id.clone())
    }

    /// Subscribes to read-only progress events (tool steps, streaming preview, token updates,
    /// settlement) emitted by this managed isolated child session.
    pub fn subscribe_progress(
        &self,
    ) -> PluginContextResult<crate::IsolatedSessionProgressSubscription> {
        self.context
            .access()?
            .subscribe_isolated_session_progress(self.context.scope(), self.id.clone())
    }
}

/// One accepted follow-up plus the turn that owns its eventual outcome.
#[derive(Clone)]
pub struct IsolatedFollowUp {
    pub receipt: IsolatedFollowUpReceipt,
    pub turn: IsolatedSessionTurnHandle,
}

/// Generation-bound control handle for one turn in an isolated session.
#[derive(Clone)]
pub struct IsolatedSessionTurnHandle {
    session_id: IsolatedSessionId,
    id: IsolatedSessionTurnId,
    context: PluginContextHandle,
}

impl IsolatedSessionTurnHandle {
    fn new(
        session_id: IsolatedSessionId,
        id: IsolatedSessionTurnId,
        context: PluginContextHandle,
    ) -> Self {
        Self {
            session_id,
            id,
            context,
        }
    }

    pub fn id(&self) -> &IsolatedSessionTurnId {
        &self.id
    }

    pub async fn wait(&self) -> PluginContextResult<IsolatedSessionOutcome> {
        let access = self.context.access()?;
        access
            .wait_for_isolated_session_turn(
                self.context.scope(),
                self.session_id.clone(),
                self.id.clone(),
            )
            .await
    }

    pub fn abort(&self) -> PluginContextResult<()> {
        self.context.access()?.abort_isolated_session_turn(
            self.context.scope(),
            self.session_id.clone(),
            self.id.clone(),
        )
    }
}

/// Stable semantic category for one entry exposed through a [`SessionSnapshot`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionEntryKind {
    Message,
    CustomMessage,
    ModelChange,
    ThinkingLevelChange,
    ActiveToolsChange,
    Compaction,
    BranchSummary,
    Custom,
    ContextEdit,
    Unknown(String),
}

#[derive(Clone, Debug)]
pub struct CustomEntryInput {
    pub custom_type: String,
    pub data: Option<Arc<RawValue>>,
}

/// Durable journal receipt for one appended custom entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CustomEntryReceipt {
    pub id: String,
    pub sequence: u64,
    pub timestamp_ms: i64,
}

/// Plugin-facing view of one session entry.
///
/// Stable entry metadata is typed while `raw` preserves the complete Pi wire
/// value, including fields introduced by newer hosts or other extensions.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionEntryView {
    inner: Arc<SessionEntryViewInner>,
}

#[derive(Debug)]
struct SessionEntryViewInner {
    shared_record: Option<SharedSessionRecord>,
    id: String,
    parent_id: Option<String>,
    timestamp_ms: i64,
    kind: SessionEntryKind,
    raw: Arc<RawValue>,
}

impl PartialEq for SessionEntryViewInner {
    fn eq(&self, other: &Self) -> bool {
        self.shared_record == other.shared_record
            && self.id == other.id
            && self.parent_id == other.parent_id
            && self.timestamp_ms == other.timestamp_ms
            && self.kind == other.kind
            && crate::raw_codec::document_eq(&self.raw, &other.raw)
    }
}

impl SessionEntryView {
    #[doc(hidden)]
    pub fn new(
        id: String,
        parent_id: Option<String>,
        timestamp_ms: i64,
        kind: SessionEntryKind,
        raw: Arc<RawValue>,
    ) -> Result<Self, pi_core::json::JsonError> {
        Ok(Self {
            inner: Arc::new(SessionEntryViewInner {
                shared_record: None,
                id,
                parent_id,
                timestamp_ms,
                kind,
                raw,
            }),
        })
    }

    #[doc(hidden)]
    pub fn from_shared_record(
        record: SharedSessionRecord,
        kind: SessionEntryKind,
        raw: Arc<RawValue>,
    ) -> Result<Self, pi_core::json::JsonError> {
        Ok(Self {
            inner: Arc::new(SessionEntryViewInner {
                id: record.id.clone(),
                parent_id: record.parent_id.clone(),
                timestamp_ms: record.timestamp_ms,
                shared_record: Some(record),
                kind,
                raw,
            }),
        })
    }

    pub fn id(&self) -> &str {
        &self.inner.id
    }

    pub fn parent_id(&self) -> Option<&str> {
        self.inner.parent_id.as_deref()
    }

    pub fn timestamp_ms(&self) -> i64 {
        self.inner.timestamp_ms
    }

    pub fn kind(&self) -> &SessionEntryKind {
        &self.inner.kind
    }

    pub fn shared_record(&self) -> Option<&SharedSessionRecord> {
        self.inner.shared_record.as_ref()
    }

    pub fn raw(&self) -> &Arc<RawValue> {
        &self.inner.raw
    }

    pub fn into_shared_raw(self) -> Arc<RawValue> {
        match Arc::try_unwrap(self.inner) {
            Ok(inner) => inner.raw,
            Err(inner) => inner.raw.clone(),
        }
    }

    pub fn into_raw(self) -> Arc<RawValue> {
        self.into_shared_raw()
    }
}

/// Immutable, typed view of the current session history for plugin callbacks.
///
/// A snapshot performs the session read once, after which entry, branch, leaf,
/// label, and header queries are local and cannot observe mixed revisions.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionSnapshot {
    inner: Arc<SessionSnapshotInner>,
}

#[derive(Debug)]
struct SessionSnapshotInner {
    id: String,
    directory: PathBuf,
    file: Option<PathBuf>,
    name: Option<String>,
    leaf_id: Option<String>,
    entries: Vec<SessionEntryView>,
    branch: Vec<SessionEntryView>,
    labels: BTreeMap<String, String>,
    raw_header: Arc<RawValue>,
}

impl PartialEq for SessionSnapshotInner {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
            && self.directory == other.directory
            && self.file == other.file
            && self.name == other.name
            && self.leaf_id == other.leaf_id
            && self.entries == other.entries
            && self.branch == other.branch
            && self.labels == other.labels
            && crate::raw_codec::document_eq(&self.raw_header, &other.raw_header)
    }
}

impl SessionSnapshot {
    #[allow(clippy::too_many_arguments)]
    #[doc(hidden)]
    pub fn new(
        id: String,
        directory: PathBuf,
        file: Option<PathBuf>,
        name: Option<String>,
        leaf_id: Option<String>,
        entries: Vec<SessionEntryView>,
        branch: Vec<SessionEntryView>,
        labels: BTreeMap<String, String>,
        raw_header: Arc<RawValue>,
    ) -> Self {
        Self {
            inner: Arc::new(SessionSnapshotInner {
                id,
                directory,
                file,
                name,
                leaf_id,
                entries,
                branch,
                labels,
                raw_header,
            }),
        }
    }

    pub fn id(&self) -> &str {
        &self.inner.id
    }

    pub fn directory(&self) -> &Path {
        &self.inner.directory
    }

    pub fn file(&self) -> Option<&Path> {
        self.inner.file.as_deref()
    }

    pub fn name(&self) -> Option<&str> {
        self.inner.name.as_deref()
    }

    pub fn entries(&self) -> &[SessionEntryView] {
        &self.inner.entries
    }

    pub fn branch(&self) -> &[SessionEntryView] {
        &self.inner.branch
    }

    pub fn entry(&self, id: &str) -> Option<&SessionEntryView> {
        self.inner.entries.iter().find(|entry| entry.id() == id)
    }

    pub fn leaf(&self) -> Option<&SessionEntryView> {
        self.inner.leaf_id.as_deref().and_then(|id| self.entry(id))
    }

    pub fn leaf_id(&self) -> Option<&str> {
        self.inner.leaf_id.as_deref()
    }

    pub fn label(&self, id: &str) -> Option<&str> {
        self.inner.labels.get(id).map(String::as_str)
    }

    pub fn labels(&self) -> &BTreeMap<String, String> {
        &self.inner.labels
    }

    pub fn raw_header(&self) -> &Arc<RawValue> {
        &self.inner.raw_header
    }

    #[doc(hidden)]
    pub fn shared_raw_header(&self) -> &Arc<RawValue> {
        &self.inner.raw_header
    }
}
