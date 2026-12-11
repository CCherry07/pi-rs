use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::sync::{Arc, Mutex, RwLock};

use pi_core::{ContentBlock, RunId, ToolCallId};
use pi_plugin::channel::ThreadKey;
use pi_plugin::{
    AbortSignal, AgentEndEvent, AgentPluginContext, Plugin, PluginError, PluginId,
    SessionPluginContext, SessionStartEvent, ToolCallBlock, ToolCallEvent, ToolCallPatch,
    ToolResultEvent, ToolResultPatch,
};
use serde_json::Value;

use super::approval_types::{
    APPROVAL_GATE_PLUGIN_ID, InlineApprovalDecision, InlineApprovalRequest,
};
use super::policy::{PolicyDecision, UnattendedPolicy};
use super::rules::{
    OwnerPermissionMode, PermissionConfig, canonical_args_hash_str, canonical_json_string,
};
use super::service::{ApprovalService, DeferApprovalParams};
use crate::outbox::clean_opt_string;
use crate::{AccessProfile, DaemonStore, DurableOutbox, OutboxTarget, RunOutboxContext};

const MAX_TRACKED_RUN_STATES: usize = 256;

#[derive(Default)]
struct RunApprovalState {
    deferred: bool,
    inline_decisions: HashMap<ToolCallId, InlineApprovalDecision>,
}

#[derive(Default)]
struct TrackedRunStates {
    order: VecDeque<RunId>,
    by_run: HashMap<RunId, RunApprovalState>,
}

impl TrackedRunStates {
    fn entry_mut(&mut self, run_id: &RunId) -> &mut RunApprovalState {
        if !self.by_run.contains_key(run_id) {
            while self.by_run.len() >= MAX_TRACKED_RUN_STATES {
                if let Some(evicted) = self.order.pop_front() {
                    self.by_run.remove(&evicted);
                } else {
                    break;
                }
            }
            self.order.push_back(run_id.clone());
            self.by_run
                .insert(run_id.clone(), RunApprovalState::default());
        }
        self.by_run
            .get_mut(run_id)
            .expect("tracked run state just inserted")
    }

    fn is_deferred(&self, run_id: &RunId) -> bool {
        self.by_run.get(run_id).is_some_and(|state| state.deferred)
    }

    fn mark_deferred(&mut self, run_id: &RunId) {
        self.entry_mut(run_id).deferred = true;
    }

    fn get_inline_decision(
        &self,
        run_id: &RunId,
        tool_call_id: &ToolCallId,
    ) -> Option<InlineApprovalDecision> {
        self.by_run
            .get(run_id)
            .and_then(|state| state.inline_decisions.get(tool_call_id))
            .cloned()
    }

    fn cache_inline_decision(
        &mut self,
        run_id: &RunId,
        tool_call_id: ToolCallId,
        decision: InlineApprovalDecision,
    ) {
        self.entry_mut(run_id)
            .inline_decisions
            .insert(tool_call_id, decision);
    }

    fn remove(&mut self, run_id: &RunId) {
        self.by_run.remove(run_id);
        self.order.retain(|id| id != run_id);
    }
}

type ClockFn = Arc<dyn Fn() -> i64 + Send + Sync>;

/// Unified [`Plugin`] enforcing [`UnattendedPolicy`], 0-token batch deferral,
/// live [`super::InlineApprover`] passthrough, and one-time [`super::ApprovalGrant`] verification.
pub struct ApprovalGatePlugin {
    service: ApprovalService,
    policy: UnattendedPolicy,
    shared_permission_mode: Option<Arc<RwLock<OwnerPermissionMode>>>,
    shared_permission_config: Option<Arc<RwLock<PermissionConfig>>>,
    access_profile: Arc<RwLock<AccessProfile>>,
    has_shared_access_profile: bool,
    default_run_context: Option<RunOutboxContext>,
    default_target: OutboxTarget,
    default_workspace: Option<String>,
    session_id_override: Option<String>,
    observed_session_id: RwLock<Option<String>>,
    clock: ClockFn,
    has_custom_clock: bool,
    run_states: Mutex<TrackedRunStates>,
}

impl Clone for ApprovalGatePlugin {
    fn clone(&self) -> Self {
        Self {
            service: self.service.clone(),
            policy: self.policy.clone(),
            shared_permission_mode: self.shared_permission_mode.clone(),
            shared_permission_config: self.shared_permission_config.clone(),
            access_profile: Arc::clone(&self.access_profile),
            has_shared_access_profile: self.has_shared_access_profile,
            default_run_context: self.default_run_context.clone(),
            default_target: self.default_target.clone(),
            default_workspace: self.default_workspace.clone(),
            session_id_override: self.session_id_override.clone(),
            observed_session_id: RwLock::new(None),
            clock: Arc::clone(&self.clock),
            has_custom_clock: self.has_custom_clock,
            run_states: Mutex::new(TrackedRunStates::default()),
        }
    }
}

impl fmt::Debug for ApprovalGatePlugin {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ApprovalGatePlugin")
            .field("service", &self.service)
            .field("policy", &self.policy)
            .field("default_target", &self.default_target)
            .field("default_workspace", &self.default_workspace)
            .field("session_id_override", &self.session_id_override)
            .finish_non_exhaustive()
    }
}

impl ApprovalGatePlugin {
    pub fn new(service: ApprovalService) -> Self {
        Self {
            service,
            policy: UnattendedPolicy::new(),
            shared_permission_mode: None,
            shared_permission_config: None,
            access_profile: Arc::new(RwLock::new(AccessProfile::owner())),
            has_shared_access_profile: false,
            default_run_context: None,
            default_target: OutboxTarget::DefaultOwner,
            default_workspace: None,
            session_id_override: None,
            observed_session_id: RwLock::new(None),
            clock: Arc::new(pi_utils::time::unix_timestamp_ms),
            has_custom_clock: false,
            run_states: Mutex::new(TrackedRunStates::default()),
        }
    }

    pub fn from_store_and_outbox(store: DaemonStore, outbox: DurableOutbox) -> Self {
        Self::new(ApprovalService::new(store, outbox))
    }

    pub fn service(&self) -> &ApprovalService {
        &self.service
    }

    pub fn policy(&self) -> &UnattendedPolicy {
        &self.policy
    }

    pub fn with_policy(mut self, policy: UnattendedPolicy) -> Self {
        self.policy = policy;
        self
    }

    /// Attaches a live shared [`OwnerPermissionMode`] handle so `pi daemon reload` can switch
    /// permission tiers without recreating already-loaded sessions.
    pub fn with_shared_permission_mode(mut self, mode: Arc<RwLock<OwnerPermissionMode>>) -> Self {
        self.shared_permission_mode = Some(mode);
        self
    }

    /// Attaches a live shared [`PermissionConfig`] (mode + declarative `deny`/`ask`/`allow`
    /// rules) so `pi daemon reload` and remembered Feishu approval rules take effect immediately
    /// across already-loaded sessions.
    pub fn with_shared_permission_config(mut self, config: Arc<RwLock<PermissionConfig>>) -> Self {
        self.shared_permission_config = Some(config);
        self
    }

    pub fn with_access_profile(mut self, profile: AccessProfile) -> Self {
        self.access_profile = Arc::new(RwLock::new(profile));
        self.has_shared_access_profile = false;
        self
    }

    pub fn with_shared_access_profile(mut self, profile: Arc<RwLock<AccessProfile>>) -> Self {
        self.access_profile = profile;
        self.has_shared_access_profile = true;
        self
    }

    pub fn with_run_context(mut self, run_context: RunOutboxContext) -> Self {
        if !self.has_shared_access_profile {
            self.access_profile = Arc::new(RwLock::new(run_context.access_profile().clone()));
        }
        self.default_target = run_context.target().clone();
        if self.default_workspace.is_none() {
            self.default_workspace = run_context.workspace().map(str::to_owned);
        }
        self.default_run_context = Some(run_context);
        self
    }

    pub fn with_target(mut self, target: OutboxTarget) -> Self {
        self.default_target = target;
        self
    }

    pub fn with_thread(mut self, thread: ThreadKey) -> Self {
        self.default_target = OutboxTarget::thread(thread);
        self
    }

    pub fn with_workspace(mut self, workspace: impl Into<String>) -> Self {
        self.default_workspace = Some(workspace.into());
        self
    }

    pub fn with_session_id(mut self, session_id: impl Into<String>) -> Self {
        self.session_id_override = Some(session_id.into());
        self
    }

    pub fn with_clock<F>(mut self, clock: F) -> Self
    where
        F: Fn() -> i64 + Send + Sync + 'static,
    {
        self.clock = Arc::new(clock);
        self.has_custom_clock = true;
        self
    }

    fn resolve_session_id(&self, context: &AgentPluginContext) -> String {
        if let Some(ref explicit) = self.session_id_override
            && !explicit.trim().is_empty()
        {
            return explicit.trim().to_owned();
        }
        if let Ok(id) = context.session.id()
            && !id.trim().is_empty()
        {
            return id;
        }
        if let Some(observed) = self
            .observed_session_id
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            && !observed.trim().is_empty()
        {
            return observed;
        }
        "standalone".to_owned()
    }

    fn resolve_run_context<'a>(
        &'a self,
        context: &'a AgentPluginContext,
    ) -> Option<&'a RunOutboxContext> {
        context
            .env()
            .get::<RunOutboxContext>()
            .or(self.default_run_context.as_ref())
    }

    fn resolve_access_profile(
        &self,
        context: &AgentPluginContext,
        run_ctx: Option<&RunOutboxContext>,
    ) -> AccessProfile {
        let env_profile = context.env().get::<AccessProfile>();
        let plugin_profile = self
            .access_profile
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();

        let any_background_wake = run_ctx
            .is_some_and(|ctx| ctx.access_profile().is_background_wake())
            || env_profile.is_some_and(AccessProfile::is_background_wake)
            || plugin_profile.is_background_wake();

        let resolved = if let Some(profile) = env_profile {
            profile.clone()
        } else if self.has_shared_access_profile {
            plugin_profile
        } else if let Some(ctx) = run_ctx {
            ctx.access_profile().clone()
        } else {
            plugin_profile
        };
        resolved.with_background_wake(any_background_wake)
    }

    fn effective_policy(&self, context: &AgentPluginContext) -> UnattendedPolicy {
        let mut policy = self.policy.clone();
        if let Some(ref shared_config) = self.shared_permission_config {
            let shared = shared_config
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            let mut merged_rules = shared.rules;
            for rule in &policy.rules().deny {
                if !merged_rules.deny.contains(rule) {
                    merged_rules.deny.push(rule.clone());
                }
            }
            for rule in &policy.rules().ask {
                if !merged_rules.ask.contains(rule) {
                    merged_rules.ask.push(rule.clone());
                }
            }
            for rule in &policy.rules().allow {
                if !merged_rules.allow.contains(rule) {
                    merged_rules.allow.push(rule.clone());
                }
            }
            policy =
                policy.with_permission_config(PermissionConfig::new(shared.mode, merged_rules));
        } else if let Some(ref shared_mode) = self.shared_permission_mode {
            let mode = *shared_mode
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            policy = policy.with_permission_mode(mode);
        }
        if let Some(active_cwd) = self
            .resolve_run_context(context)
            .and_then(RunOutboxContext::active_cwd)
        {
            policy = policy.with_cwd(active_cwd);
        }
        let Ok(infos) = context.session.tool_infos() else {
            return policy;
        };
        let discovered_readonly_mcp = infos.into_iter().filter_map(|info| {
            (info.discovery.origin == pi_plugin::ToolOrigin::Mcp
                && info.spec.execution_mode == pi_core::ToolExecutionMode::Parallel)
                .then_some(info.spec.name)
        });
        policy.with_readonly_tools(discovered_readonly_mcp)
    }

    fn resolve_now_ms(&self, run_ctx: Option<&RunOutboxContext>) -> i64 {
        if self.has_custom_clock {
            return (self.clock)();
        }
        run_ctx.map_or_else(|| (self.clock)(), RunOutboxContext::now_ms_or_wall_clock)
    }

    fn is_run_deferred(&self, run_id: &RunId) -> bool {
        self.run_states
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_deferred(run_id)
    }

    fn mark_run_deferred(&self, run_id: &RunId) {
        self.run_states
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .mark_deferred(run_id);
    }

    async fn resolve_inline_decision(
        &self,
        run_id: &RunId,
        tool_call_id: &ToolCallId,
        request: InlineApprovalRequest,
        signal: AbortSignal,
    ) -> Option<InlineApprovalDecision> {
        if let Some(cached) = self
            .run_states
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_inline_decision(run_id, tool_call_id)
        {
            return Some(cached);
        }

        let approver = self.service.inline_approver(&request.session_id)?;
        let decision = approver.prompt_approval(request, signal).await;

        self.run_states
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .cache_inline_decision(run_id, tool_call_id.clone(), decision.clone());
        Some(decision)
    }
}

#[pi_plugin::plugin]
impl Plugin for ApprovalGatePlugin {
    fn id(&self) -> PluginId {
        PluginId::new(APPROVAL_GATE_PLUGIN_ID)
    }

    async fn session_start(
        &self,
        context: &SessionPluginContext,
        _event: &SessionStartEvent,
    ) -> Result<(), PluginError> {
        let id = context.identity().id.trim();
        if !id.is_empty() {
            *self
                .observed_session_id
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(id.to_owned());
        }
        Ok(())
    }

    async fn tool_call(
        &self,
        context: AgentPluginContext,
        event: ToolCallEvent,
    ) -> Result<ToolCallPatch, PluginError> {
        let session_id = self.resolve_session_id(&context);
        let run_ctx = self.resolve_run_context(&context);
        let profile = self.resolve_access_profile(&context, run_ctx);
        let now_ms = self.resolve_now_ms(run_ctx);
        let workspace = run_ctx
            .and_then(RunOutboxContext::workspace)
            .or(self.default_workspace.as_deref())
            .map(str::to_owned);

        let parsed_args: Value = match serde_json::from_str(event.validated_args.get()) {
            Ok(val) => val,
            Err(error) => {
                let terminate = self.is_run_deferred(context.run_id());
                return Ok(ToolCallPatch {
                    arguments: None,
                    block: Some(ToolCallBlock {
                        reason: format!(
                            "Blocked `{}` due to unparseable JSON arguments: {error}",
                            event.tool_call.name
                        ),
                        terminate,
                    }),
                });
            }
        };

        let policy = self.effective_policy(&context);
        match policy.evaluate(&profile, &event.tool_call.name, &parsed_args) {
            PolicyDecision::Allow => Ok(ToolCallPatch::default()),
            PolicyDecision::Deny { reason } => {
                let terminate = self.is_run_deferred(context.run_id());
                Ok(ToolCallPatch {
                    arguments: None,
                    block: Some(ToolCallBlock { reason, terminate }),
                })
            }
            PolicyDecision::DeferForApproval { summary } => {
                let canonical_json = canonical_json_string(&parsed_args);
                let args_hash = canonical_args_hash_str(&canonical_json);

                // 1. Verify and atomically consume a one-time ApprovalGrant bound to
                //    (session_id, tool_name, canonical_args_hash).
                if let Some(_grant) = self
                    .service
                    .consume_matching_grant(&session_id, &event.tool_call.name, &args_hash, now_ms)
                    .map_err(|err| PluginError::Failure(err.to_string()))?
                {
                    return Ok(ToolCallPatch::default());
                }

                // 2. Consult online InlineApprover (`pi attach`) if attached to `session_id`.
                if let Some(decision) = self
                    .resolve_inline_decision(
                        context.run_id(),
                        &event.tool_call.id,
                        InlineApprovalRequest {
                            session_id: session_id.clone(),
                            run_id: context.run_id().as_str().to_owned(),
                            tool_call_id: event.tool_call.id.as_str().to_owned(),
                            tool_name: event.tool_call.name.clone(),
                            canonical_args_json: canonical_json.clone(),
                            canonical_args_hash: args_hash.clone(),
                            summary: summary.clone(),
                            workspace,
                        },
                        context.signal().clone(),
                    )
                    .await
                {
                    match decision {
                        InlineApprovalDecision::Approve => {
                            return Ok(ToolCallPatch::default());
                        }
                        InlineApprovalDecision::Reject { reason } => {
                            let terminate = self.is_run_deferred(context.run_id());
                            let msg = match clean_opt_string(reason) {
                                Some(note) => format!(
                                    "Tool `{}` rejected by attached user: {note}",
                                    event.tool_call.name
                                ),
                                None => format!(
                                    "Tool `{}` rejected by attached user.",
                                    event.tool_call.name
                                ),
                            };
                            return Ok(ToolCallPatch {
                                arguments: None,
                                block: Some(ToolCallBlock {
                                    reason: msg,
                                    terminate,
                                }),
                            });
                        }
                        InlineApprovalDecision::Revise { instruction } => {
                            let terminate = self.is_run_deferred(context.run_id());
                            return Ok(ToolCallPatch {
                                arguments: None,
                                block: Some(ToolCallBlock {
                                    reason: format!(
                                        "Tool `{}` blocked with revision instruction from attached user: {}",
                                        event.tool_call.name,
                                        instruction.trim()
                                    ),
                                    terminate,
                                }),
                            });
                        }
                        InlineApprovalDecision::DeferToAsync => {}
                    }
                }

                // 3. Unattended 0-token deferral: persist PendingApproval + Outbox ApprovalRequest,
                //    mark the run deferred so sibling tool results also set `terminate = true`,
                //    and block with `terminate: true`.
                let (pending, _outbox_record) = self
                    .service
                    .defer_and_enqueue(DeferApprovalParams {
                        session_id: &session_id,
                        run_id: context.run_id().as_str(),
                        tool_call_id: event.tool_call.id.as_str(),
                        tool_name: &event.tool_call.name,
                        canonical_args_json: canonical_json,
                        canonical_args_hash: args_hash,
                        summary,
                        run_ctx,
                        fallback_target: &self.default_target,
                        fallback_workspace: self.default_workspace.as_deref(),
                        now_ms,
                    })
                    .map_err(|err| PluginError::Failure(err.to_string()))?;

                self.mark_run_deferred(context.run_id());

                Ok(ToolCallPatch {
                    arguments: None,
                    block: Some(ToolCallBlock {
                        reason: format!(
                            "Paused pending human approval ({}): {}",
                            pending.approval_id, pending.summary
                        ),
                        terminate: true,
                    }),
                })
            }
        }
    }

    async fn tool_result(
        &self,
        context: AgentPluginContext,
        event: ToolResultEvent,
    ) -> Result<ToolResultPatch, PluginError> {
        if self.is_run_deferred(context.run_id()) {
            return Ok(ToolResultPatch {
                terminate: Some(true),
                ..Default::default()
            });
        }

        // In sequential tool batches (such as `read` + `bash`), `read` finishes and invokes
        // `tool_result` BEFORE `bash` enters `tool_call`. Inspect remaining sibling tool calls
        // in `event.assistant_message.content` so `read`'s result is patched to `terminate = true`
        // whenever a later sibling in the same turn will defer.
        let mut saw_current = false;
        let mut remaining_siblings = Vec::new();
        for block in &event.assistant_message.content {
            if let ContentBlock::ToolCall(call) = block {
                if saw_current {
                    remaining_siblings.push(call);
                } else if call.id == event.tool_call.id {
                    saw_current = true;
                }
            }
        }

        if remaining_siblings.is_empty() {
            return Ok(ToolResultPatch::default());
        }

        let session_id = self.resolve_session_id(&context);
        let run_ctx = self.resolve_run_context(&context);
        let profile = self.resolve_access_profile(&context, run_ctx);
        let now_ms = self.resolve_now_ms(run_ctx);
        let workspace = run_ctx
            .and_then(RunOutboxContext::workspace)
            .or(self.default_workspace.as_deref())
            .map(str::to_owned);

        let policy = self.effective_policy(&context);
        let mut needed_grants: HashMap<(String, String), usize> = HashMap::new();
        for sibling in remaining_siblings {
            let Ok(sibling_args) = serde_json::from_str::<Value>(sibling.arguments.get()) else {
                continue;
            };
            let PolicyDecision::DeferForApproval { summary } =
                policy.evaluate(&profile, &sibling.name, &sibling_args)
            else {
                continue;
            };

            let canonical_json = canonical_json_string(&sibling_args);
            let args_hash = canonical_args_hash_str(&canonical_json);
            let needed = needed_grants
                .entry((sibling.name.clone(), args_hash.clone()))
                .or_insert(0);
            *needed += 1;

            let available = self
                .service
                .count_available_grants(&session_id, &sibling.name, &args_hash, now_ms)
                .map_err(|err| PluginError::Failure(err.to_string()))?;
            if available >= *needed {
                continue;
            }

            let inline_decision = self
                .resolve_inline_decision(
                    context.run_id(),
                    &sibling.id,
                    InlineApprovalRequest {
                        session_id: session_id.clone(),
                        run_id: context.run_id().as_str().to_owned(),
                        tool_call_id: sibling.id.as_str().to_owned(),
                        tool_name: sibling.name.clone(),
                        canonical_args_json: canonical_json,
                        canonical_args_hash: args_hash,
                        summary,
                        workspace: workspace.clone(),
                    },
                    context.signal().clone(),
                )
                .await;

            match inline_decision {
                Some(
                    InlineApprovalDecision::Approve
                    | InlineApprovalDecision::Reject { .. }
                    | InlineApprovalDecision::Revise { .. },
                ) => continue,
                None | Some(InlineApprovalDecision::DeferToAsync) => {
                    self.mark_run_deferred(context.run_id());
                    return Ok(ToolResultPatch {
                        terminate: Some(true),
                        ..Default::default()
                    });
                }
            }
        }

        Ok(ToolResultPatch::default())
    }

    async fn agent_end(
        &self,
        context: AgentPluginContext,
        _event: AgentEndEvent,
    ) -> Result<(), PluginError> {
        self.run_states
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(context.run_id());
        Ok(())
    }
}
