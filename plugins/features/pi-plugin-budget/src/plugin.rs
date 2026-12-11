use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use pi_core::{PluginId, RunId};
use pi_plugin::{
    AgentPluginContext, BoundaryResult, InputContext, InputEvent, InputPatch, MessageEndEvent,
    MessageEndPatch, Plugin, PluginError, PrepareContext, PrepareResult, RegisterContext,
    SessionBeforeCompactEvent, SessionBeforeCompactResult, SessionBeforeTreeEvent,
    SessionBeforeTreeResult, SessionCompactEvent, SessionPluginContext, SessionStartEvent,
    SessionTreeEvent, TurnEndEvent, TurnStartEvent,
};
use serde::{Deserialize, Serialize};

use crate::BUDGET_PLUGIN_ID;
use crate::service::BudgetService;

#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct BudgetPluginOptions {
    #[serde(default)]
    pub agent_dir: Option<String>,
    #[serde(default)]
    pub origin_override: Option<String>,
}

#[derive(Clone)]
pub struct BudgetPlugin {
    service: Arc<BudgetService>,
    origin_override: Option<String>,
    aborted_runs: Arc<Mutex<HashMap<RunId, String>>>,
}

impl BudgetPlugin {
    pub fn new(service: Arc<BudgetService>) -> Self {
        Self {
            service,
            origin_override: None,
            aborted_runs: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn with_origin_override(mut self, origin: impl Into<String>) -> Self {
        self.origin_override = Some(origin.into());
        self
    }

    pub fn service(&self) -> &Arc<BudgetService> {
        &self.service
    }
}

#[pi_plugin::plugin]
impl Plugin for BudgetPlugin {
    type Options = BudgetPluginOptions;

    fn prepare(context: &PrepareContext, options: Self::Options) -> PrepareResult<Option<Self>> {
        #[cfg(feature = "sqlite")]
        {
            let dir = options.agent_dir.or_else(|| {
                context
                    .env()
                    .metadata::<String>("pi-rs.agent-dir")
                    .ok()
                    .flatten()
            });
            let Some(dir) = dir.filter(|d| !d.trim().is_empty()) else {
                return Ok(None);
            };
            let service = BudgetService::from_agent_dir(dir);
            let mut plugin = Self::new(service);
            if let Some(origin) = options.origin_override.filter(|o| !o.trim().is_empty()) {
                plugin = plugin.with_origin_override(origin);
            }
            Ok(Some(plugin))
        }
        #[cfg(not(feature = "sqlite"))]
        {
            let _ = (context, options);
            Ok(None)
        }
    }

    fn id(&self) -> PluginId {
        PluginId::new(BUDGET_PLUGIN_ID)
    }

    fn register(&self, context: &mut RegisterContext<'_>) -> pi_plugin::Result<()> {
        context.register_command(Arc::new(crate::command::BudgetCommand::new(Arc::clone(
            &self.service,
        ))))
    }

    async fn session_start(
        &self,
        context: &SessionPluginContext,
        event: &SessionStartEvent,
    ) -> std::result::Result<(), PluginError> {
        if matches!(context.ui.mode(), Ok(pi_plugin::PresentationMode::Tui)) {
            let active_provider = active_provider_from_models(&context.models);
            let text = self.service.footer_status_text(active_provider.as_deref());
            if text.is_some() || event.reason == pi_plugin::SessionStartReason::Reload {
                let _ = context.ui.notification(pi_plugin::UiNotification::Status {
                    key: "budget".into(),
                    text,
                });
            }
        }
        Ok(())
    }

    async fn input(
        &self,
        context: InputContext,
        event: InputEvent,
    ) -> std::result::Result<InputPatch, PluginError> {
        let trimmed = event.text.trim_start();
        if trimmed.starts_with('/') || trimmed.starts_with('!') {
            return Ok(InputPatch::Continue);
        }
        if !matches!(context.ui.mode(), Ok(pi_plugin::PresentationMode::Tui)) {
            return Ok(InputPatch::Continue);
        }
        let req = check_request_from_models(&context.models);
        match self.service.check_pre_flight(&req) {
            Ok(Some(stale_warn)) => {
                let _ = context
                    .ui
                    .notify(pi_plugin::NoticeLevel::Warning, stale_warn);
                Ok(InputPatch::Continue)
            }
            Ok(None) => Ok(InputPatch::Continue),
            Err(rejection) => {
                if let Some(stale_warn) = rejection.stale_config_warning {
                    let _ = context
                        .ui
                        .notify(pi_plugin::NoticeLevel::Warning, stale_warn);
                }
                let _ = context
                    .ui
                    .notify(pi_plugin::NoticeLevel::Error, rejection.reason);
                self.push_tui_status(&context.ui, Some(&req.provider_id));
                Ok(InputPatch::Handled)
            }
        }
    }

    async fn turn_start(
        &self,
        context: AgentPluginContext,
        _event: TurnStartEvent,
    ) -> std::result::Result<(), PluginError> {
        let req = check_request_from_models(&context.models);
        match self.service.check_pre_flight(&req) {
            Ok(Some(stale_warn)) => {
                let _ = context
                    .ui
                    .notify(pi_plugin::NoticeLevel::Warning, stale_warn);
            }
            Ok(None) => {}
            Err(rejection) => {
                if let Some(stale_warn) = rejection.stale_config_warning {
                    let _ = context
                        .ui
                        .notify(pi_plugin::NoticeLevel::Warning, stale_warn);
                }
                self.aborted_runs
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(context.run_id().clone(), rejection.reason.clone());
                let _ = context
                    .ui
                    .notify(pi_plugin::NoticeLevel::Error, rejection.reason);
                self.push_tui_status(&context.ui, Some(&req.provider_id));
                let _ = context.session.abort();
            }
        }
        Ok(())
    }

    async fn turn_end(
        &self,
        context: AgentPluginContext,
        event: TurnEndEvent,
    ) -> std::result::Result<BoundaryResult, PluginError> {
        // `agent_loop` ORs boundary `continue_run` with `!batch.terminate`, so `ToolUse` turns
        // always enter Turn 2 `turn_start` (which owns the single pre-flight abort + error notice
        // and records `StopReason::Aborted` for non-zero `-p` exit status). Here we simply decline
        // boundary continuation without emitting a duplicate error notification.
        let wants_continue = event.boundary.as_ref().is_some_and(|b| b.continue_run)
            || event.message.stop_reason == pi_core::StopReason::ToolUse;
        if wants_continue {
            let req = check_request_from_models(&context.models);
            if self.service.check_pre_flight(&req).is_err() {
                return Ok(BoundaryResult {
                    entries: None,
                    continue_run: Some(false),
                });
            }
        }
        Ok(BoundaryResult::default())
    }

    async fn message_end(
        &self,
        context: AgentPluginContext,
        event: MessageEndEvent,
    ) -> std::result::Result<MessageEndPatch, PluginError> {
        match &event.message {
            pi_core::Message::Assistant(assistant) => {
                if assistant.stop_reason == pi_core::StopReason::Aborted
                    && let Some(reason) = self
                        .aborted_runs
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .remove(context.run_id())
                {
                    let mut patched = (**assistant).clone();
                    patched.error_message = Some(reason);
                    return Ok(MessageEndPatch {
                        message: Some(pi_core::Message::assistant(patched)),
                    });
                }

                if assistant.usage.total_tokens > 0 || assistant.usage.cost.total > 0.0 {
                    let session_key = context.session.id().unwrap_or_default();
                    let origin = self.resolve_origin(&context.session);
                    let outcome = self.service.record_usage_and_evaluate(
                        &session_key,
                        Some(context.run_id().as_str()),
                        &origin,
                        assistant.provider.as_str(),
                        assistant.model.as_str(),
                        &assistant.usage,
                    );
                    for warning in outcome.warnings {
                        let _ = context.ui.notify(pi_plugin::NoticeLevel::Warning, warning);
                    }
                    self.push_raw_tui_status(&context.ui, outcome.footer_status);
                }
            }
            pi_core::Message::ToolResult(tool_result) => {
                if let Some(usage) = &tool_result.usage
                    && (usage.total_tokens > 0 || usage.cost.total > 0.0)
                {
                    let req = check_request_from_models(&context.models);
                    let session_key = context.session.id().unwrap_or_default();
                    let origin = self.resolve_origin(&context.session);
                    let outcome = self.service.record_usage_and_evaluate(
                        &session_key,
                        Some(context.run_id().as_str()),
                        &origin,
                        &req.provider_id,
                        &req.model_id,
                        usage,
                    );
                    for warning in outcome.warnings {
                        let _ = context.ui.notify(pi_plugin::NoticeLevel::Warning, warning);
                    }
                    self.push_raw_tui_status(&context.ui, outcome.footer_status);
                }
            }
            _ => {}
        }
        Ok(MessageEndPatch::default())
    }

    async fn session_before_compact(
        &self,
        context: &SessionPluginContext,
        _event: &SessionBeforeCompactEvent,
    ) -> std::result::Result<Option<SessionBeforeCompactResult>, PluginError> {
        let req = check_request_from_models(&context.models);
        if let Err(rejection) = self.service.check_pre_flight(&req) {
            let _ = context
                .ui
                .notify(pi_plugin::NoticeLevel::Error, rejection.reason);
            self.push_tui_status(&context.ui, Some(&req.provider_id));
            return Ok(Some(SessionBeforeCompactResult {
                cancel: true,
                compaction: None,
            }));
        }
        Ok(None)
    }

    async fn session_compact(
        &self,
        context: &SessionPluginContext,
        event: &SessionCompactEvent,
    ) -> std::result::Result<(), PluginError> {
        if let Some(usage) = &event.compaction_entry.usage
            && (usage.total_tokens > 0 || usage.cost.total > 0.0)
        {
            let req = check_request_from_models(&context.models);
            let outcome = self.service.record_usage_and_evaluate(
                &context.identity().id,
                None,
                "compaction",
                &req.provider_id,
                &req.model_id,
                usage,
            );
            for warning in outcome.warnings {
                let _ = context.ui.notify(pi_plugin::NoticeLevel::Warning, warning);
            }
            self.push_raw_tui_status(&context.ui, outcome.footer_status);
        }
        Ok(())
    }

    async fn session_before_tree(
        &self,
        context: &SessionPluginContext,
        event: &SessionBeforeTreeEvent,
    ) -> std::result::Result<Option<SessionBeforeTreeResult>, PluginError> {
        if !event.preparation.user_wants_summary {
            return Ok(None);
        }
        let req = check_request_from_models(&context.models);
        if let Err(rejection) = self.service.check_pre_flight(&req) {
            let _ = context
                .ui
                .notify(pi_plugin::NoticeLevel::Error, rejection.reason);
            self.push_tui_status(&context.ui, Some(&req.provider_id));
            return Ok(Some(SessionBeforeTreeResult {
                cancel: true,
                ..Default::default()
            }));
        }
        Ok(None)
    }

    async fn session_tree(
        &self,
        context: &SessionPluginContext,
        event: &SessionTreeEvent,
    ) -> std::result::Result<(), PluginError> {
        if let Some(usage) = event.summary_entry.as_ref().and_then(|e| e.usage.as_ref())
            && (usage.total_tokens > 0 || usage.cost.total > 0.0)
        {
            let req = check_request_from_models(&context.models);
            let outcome = self.service.record_usage_and_evaluate(
                &context.identity().id,
                None,
                "branch_summary",
                &req.provider_id,
                &req.model_id,
                usage,
            );
            for warning in outcome.warnings {
                let _ = context.ui.notify(pi_plugin::NoticeLevel::Warning, warning);
            }
            self.push_raw_tui_status(&context.ui, outcome.footer_status);
        }
        Ok(())
    }
}

impl BudgetPlugin {
    fn resolve_origin(&self, session: &pi_plugin::SessionContext) -> String {
        if let Some(override_origin) = &self.origin_override {
            return override_origin.clone();
        }
        match session.execution_origin() {
            Ok(pi_plugin::SessionExecutionOrigin::Subagent) => "subagent".into(),
            _ => "user".into(),
        }
    }

    fn push_tui_status(&self, ui: &pi_plugin::UiContext, active_provider: Option<&str>) {
        if matches!(ui.mode(), Ok(pi_plugin::PresentationMode::Tui)) {
            let text = self.service.footer_status_text(active_provider);
            let _ = ui.notification(pi_plugin::UiNotification::Status {
                key: "budget".into(),
                text,
            });
        }
    }

    fn push_raw_tui_status(&self, ui: &pi_plugin::UiContext, text: Option<String>) {
        if matches!(ui.mode(), Ok(pi_plugin::PresentationMode::Tui)) {
            let _ = ui.notification(pi_plugin::UiNotification::Status {
                key: "budget".into(),
                text,
            });
        }
    }
}

fn active_provider_from_models(models: &pi_plugin::ModelsContext) -> Option<String> {
    if let Ok(Some(spec)) = models.current() {
        return Some(spec.provider.to_string());
    }
    models
        .selection()
        .ok()
        .flatten()
        .map(|sel| sel.provider.to_string())
}

fn check_request_from_models(
    models: &pi_plugin::ModelsContext,
) -> crate::service::BudgetCheckRequest {
    if let Ok(Some(spec)) = models.current() {
        return crate::service::BudgetCheckRequest {
            provider_id: spec.provider.to_string(),
            model_id: spec.id.to_string(),
            model_cost: Some(spec.cost),
        };
    }
    if let Ok(Some(sel)) = models.selection() {
        return crate::service::BudgetCheckRequest {
            provider_id: sel.provider.to_string(),
            model_id: sel.model_id.to_string(),
            model_cost: None,
        };
    }
    crate::service::BudgetCheckRequest {
        provider_id: String::new(),
        model_id: String::new(),
        model_cost: None,
    }
}

#[cfg(test)]
mod tests {
    use chrono::DateTime;
    use pi_core::{
        ContentBlock, Message, ResponseMetadata, StopReason, StreamEvent, ToolCallId, Usage,
        UsageCost,
    };
    use pi_plugin::{NoticeLevel, PresentationMode, UiNotification};
    use pi_runtime::PiRuntime;
    use pi_session::{
        AgentSession, AgentSessionOptions, PiPluginContext, PluginContextBinding, PluginUiBridge,
        PromptOutcome, SessionIdentity,
    };
    use pi_test_support::{ScriptedProviderPlugin, ScriptedTurn, TestToolsPlugin};

    use super::*;
    use crate::clock::ManualClock;
    use crate::config::{BudgetConfig, InMemoryBudgetConfigStore};
    use crate::store::{BudgetStore, InMemoryBudgetStore, SpendEvent};
    use crate::subscription::StaticSubscriptionClassifier;

    fn ts(rfc3339: &str) -> i64 {
        DateTime::parse_from_rfc3339(rfc3339)
            .unwrap()
            .timestamp_millis()
    }

    #[derive(Default)]
    struct RecordingBridge {
        notices: Mutex<Vec<(NoticeLevel, String)>>,
        statuses: Mutex<Vec<(String, Option<String>)>>,
    }

    #[async_trait::async_trait]
    impl PluginUiBridge for RecordingBridge {
        fn notify(&self, level: NoticeLevel, message: String) -> Result<bool, String> {
            self.notices.lock().unwrap().push((level, message));
            Ok(true)
        }
        fn notification(&self, notification: UiNotification) -> Result<bool, String> {
            match notification {
                UiNotification::Status { key, text } => {
                    self.statuses.lock().unwrap().push((key, text));
                    Ok(true)
                }
                UiNotification::Notify { message, level } => {
                    self.notify(level.unwrap_or(NoticeLevel::Info), message)
                }
                _ => Ok(false),
            }
        }
        fn ui_command(&self, _: String, _: pi_plugin::UiCommand) -> Result<(), String> {
            Ok(())
        }
    }

    fn make_service(window_usd: f64, spent_usd: f64) -> Arc<BudgetService> {
        let cfg = BudgetConfig::from_json_str(&format!(
            r#"{{
                "enabled": true,
                "timezone": "Asia/Shanghai",
                "global": {{
                    "start": "2026-12-01",
                    "end": "2026-12-31",
                    "limitUsd": 200.0,
                    "window": {{ "length": "7d", "limitUsd": {window_usd} }}
                }}
            }}"#
        ))
        .unwrap();
        let now = ts("2026-12-10T12:00:00+08:00");
        let store = Arc::new(InMemoryBudgetStore::new());
        if spent_usd > 0.0 {
            store
                .record_spend(&SpendEvent {
                    timestamp_ms: now - 1_000,
                    provider_id: "scripted".into(),
                    model_id: "test".into(),
                    is_subscription: false,
                    session_id: Some("prior".into()),
                    run_id: Some("r0".into()),
                    origin: "user".into(),
                    input_tokens: 1_000,
                    output_tokens: 500,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                    cost_usd: spent_usd,
                    cost_from_provider: true,
                })
                .unwrap();
        }
        BudgetService::new(
            Arc::new(InMemoryBudgetConfigStore::new(Some(cfg))),
            Ok(store),
            Arc::new(ManualClock::new(now)),
            Arc::new(StaticSubscriptionClassifier),
        )
    }

    #[tokio::test]
    async fn tui_input_blocks_prompts_at_100_percent_but_allows_slash_commands_and_shell_shorthand()
    {
        let service = make_service(30.0, 30.50);
        let scripted =
            ScriptedProviderPlugin::scripted([ScriptedTurn::Text("ok after unlock".into())]);
        let provider_probe = scripted.provider();
        let bridge = Arc::new(RecordingBridge::default());
        let access = Arc::new(
            PiPluginContext::new(PresentationMode::Tui, PluginContextBinding::new())
                .with_ui_bridge(bridge.clone()),
        );
        let runtime = PiRuntime::builder()
            .plugin(BudgetPlugin::new(service.clone()))
            .provider(scripted)
            .agent_options(pi_agent::AgentOptions {
                provider_id: "scripted".into(),
                model_id: "test".into(),
                ..Default::default()
            })
            .plugin_context(access.clone())
            .build()
            .unwrap();
        let runtime_probe = runtime.clone();
        let session = AgentSession::create_ephemeral(runtime, AgentSessionOptions::default())
            .await
            .unwrap();
        access.bind_generation_session(session.clone());

        // 1. Normal prompt is blocked in `input` before reaching provider (0 requests sent!).
        let blocked = session.prompt("hello").await.unwrap();
        assert!(matches!(blocked, PromptOutcome::Handled));
        assert!(provider_probe.requests().is_empty());
        assert!(
            bridge.notices.lock().unwrap().iter().any(
                |(lvl, msg)| *lvl == NoticeLevel::Error && msg.contains("Budget limit reached")
            )
        );

        // 1b. Both `/budget window 90` and `!git status` pass through `input` (`InputPatch::Continue`) even while blocked.
        for passthrough in ["/budget window 90", "!git status"] {
            let prep = runtime_probe
                .prepare_submission_after_command_with_source(
                    passthrough.into(),
                    passthrough.into(),
                    None,
                    pi_plugin::InputSource::Interactive,
                )
                .await
                .unwrap();
            assert!(
                matches!(prep, pi_runtime::PreparedTextSubmission::Agent(_)),
                "expected InputPatch::Continue for {passthrough}"
            );
        }

        // 2. `/budget window 90` runs even while blocked and unlocks the gate!
        let cmd_out = session.prompt("/budget window 90").await.unwrap();
        assert!(matches!(cmd_out, PromptOutcome::Handled));

        // 3. Subsequent prompt now goes through to the provider!
        let unlocked = session.prompt("hello").await.unwrap();
        assert!(matches!(unlocked, PromptOutcome::Agent(_)));
        assert_eq!(provider_probe.requests().len(), 1);
    }

    #[tokio::test]
    async fn turn_start_aborts_before_provider_stream_and_message_end_patches_exact_budget_reason()
    {
        let service = make_service(30.0, 30.00);
        let scripted = ScriptedProviderPlugin::scripted([ScriptedTurn::Text("unreachable".into())]);
        let provider_probe = scripted.provider();
        let bridge = Arc::new(RecordingBridge::default());
        let access = Arc::new(
            PiPluginContext::new(PresentationMode::Print, PluginContextBinding::new())
                .with_ui_bridge(bridge.clone()),
        );
        let runtime = PiRuntime::builder()
            .plugin(BudgetPlugin::new(service.clone()))
            .provider(scripted)
            .agent_options(pi_agent::AgentOptions {
                provider_id: "scripted".into(),
                model_id: "test".into(),
                ..Default::default()
            })
            .plugin_context(access.clone())
            .build()
            .unwrap();
        let session = AgentSession::create_ephemeral(runtime, AgentSessionOptions::default())
            .await
            .unwrap();
        access.bind_generation_session(session.clone());

        let outcome = session.prompt("run task").await.unwrap();
        assert!(
            provider_probe.requests().is_empty(),
            "provider.stream must never be polled when turn_start aborts!"
        );
        let PromptOutcome::Agent(agent_outcome) = outcome else {
            panic!("expected Agent outcome in Print mode");
        };
        let last_assistant = agent_outcome
            .new_messages
            .iter()
            .rev()
            .find_map(|m| match m {
                Message::Assistant(a) => Some(a),
                _ => None,
            })
            .expect("expected aborted assistant message");
        assert_eq!(last_assistant.stop_reason, StopReason::Aborted);
        let err_msg = last_assistant.error_message.as_deref().unwrap_or("");
        assert!(
            err_msg.contains("Budget limit reached"),
            "expected budget reason, got: {err_msg}"
        );
    }

    #[tokio::test]
    async fn multi_turn_tool_loop_stops_at_turn_end_after_crossing_limit_without_dangling_tool_call()
     {
        let service = make_service(30.0, 0.0);
        let expensive_tool_turn = ScriptedTurn::Events(vec![
            StreamEvent::Start {
                metadata: ResponseMetadata::new("scripted".into(), "test".into(), "scripted", 0),
            },
            StreamEvent::ToolCallStart {
                content_index: 0,
                id: ToolCallId::new("call_1"),
                name: "echo".into(),
            },
            StreamEvent::ToolCallDelta {
                content_index: 0,
                arguments_delta: r#"{"text":"hi"}"#.into(),
            },
            StreamEvent::ToolCallEnd {
                content_index: 0,
                thought_signature: None,
            },
            StreamEvent::Done {
                reason: StopReason::ToolUse,
                usage: Usage {
                    input: 1_000,
                    output: 500,
                    total_tokens: 1_500,
                    cost: UsageCost {
                        total_from_provider: Some(true),
                        total: 31.0,
                        ..Default::default()
                    },
                    ..Default::default()
                },
            },
        ]);
        let scripted = ScriptedProviderPlugin::scripted([
            expensive_tool_turn,
            ScriptedTurn::Text("Turn 2 must not run".into()),
        ]);
        let provider_probe = scripted.provider();
        let bridge = Arc::new(RecordingBridge::default());
        let access = Arc::new(
            PiPluginContext::new(PresentationMode::Print, PluginContextBinding::new())
                .with_ui_bridge(bridge.clone()),
        );
        let runtime = PiRuntime::builder()
            .plugin(TestToolsPlugin::default())
            .plugin(BudgetPlugin::new(service.clone()))
            .provider(scripted)
            .agent_options(pi_agent::AgentOptions {
                provider_id: "scripted".into(),
                model_id: "test".into(),
                ..Default::default()
            })
            .plugin_context(access.clone())
            .build()
            .unwrap();
        let session = AgentSession::create_ephemeral(runtime, AgentSessionOptions::default())
            .await
            .unwrap();
        access.bind_generation_session(session.clone());

        let PromptOutcome::Agent(outcome) = session.prompt("do tool").await.unwrap() else {
            panic!("expected Agent outcome");
        };
        assert_eq!(
            provider_probe.requests().len(),
            1,
            "Turn 2 must not be sent after Turn 1 breached $30 window"
        );
        let has_tool_call = outcome.new_messages.iter().any(|m| {
            matches!(m, Message::Assistant(a) if a.content.iter().any(|b| matches!(b, ContentBlock::ToolCall(_))))
        });
        let has_tool_result = outcome
            .new_messages
            .iter()
            .any(|m| matches!(m, Message::ToolResult(_)));
        assert!(has_tool_call && has_tool_result);
        let error_notices: Vec<_> = bridge
            .notices
            .lock()
            .unwrap()
            .iter()
            .filter(|(lvl, msg)| *lvl == NoticeLevel::Error && msg.contains("Budget limit reached"))
            .cloned()
            .collect();
        assert_eq!(
            error_notices.len(),
            1,
            "expected a single error notice across turn_end/turn_start, got: {error_notices:?}"
        );
    }

    #[tokio::test]
    async fn compaction_and_tree_summary_are_gated_while_plain_tree_navigation_is_allowed() {
        let service = make_service(30.0, 30.0);
        let plugin = BudgetPlugin::new(service);
        let session_ctx = SessionPluginContext::unavailable_for_testing(
            PluginId::new(BUDGET_PLUGIN_ID),
            1,
            SessionIdentity {
                id: "s1".into(),
                path: std::path::PathBuf::new(),
                parent_session_id: None,
            },
        );
        let (_, signal) = pi_core::AbortHandle::new();
        let compact_res = plugin
            .session_before_compact(
                &session_ctx,
                &SessionBeforeCompactEvent {
                    preparation: pi_core::session::CompactionPreparation {
                        first_kept_entry_id: None,
                        messages_to_summarize: Vec::new(),
                        turn_prefix_messages: Vec::new(),
                        retained_tail: Vec::new(),
                        is_split_turn: false,
                        tokens_before: 1_000,
                        previous_summary: None,
                        file_ops: Default::default(),
                        settings: Default::default(),
                    },
                    branch_entries: Vec::new(),
                    custom_instructions: None,
                    reason: pi_core::session::CompactionReason::Manual,
                    will_retry: false,
                    signal: signal.clone(),
                },
            )
            .await
            .unwrap();
        assert_eq!(
            compact_res,
            Some(SessionBeforeCompactResult {
                cancel: true,
                compaction: None,
            })
        );

        let tree_with_summary = plugin
            .session_before_tree(
                &session_ctx,
                &SessionBeforeTreeEvent {
                    preparation: pi_plugin::TreePreparation {
                        target_id: Some("e1".into()),
                        old_leaf_id: Some("e2".into()),
                        common_ancestor_id: None,
                        entries_to_summarize: Vec::new(),
                        user_wants_summary: true,
                        custom_instructions: None,
                        replace_instructions: false,
                        label: None,
                    },
                    signal: signal.clone(),
                },
            )
            .await
            .unwrap();
        assert!(tree_with_summary.is_some_and(|r| r.cancel));

        let tree_without_summary = plugin
            .session_before_tree(
                &session_ctx,
                &SessionBeforeTreeEvent {
                    preparation: pi_plugin::TreePreparation {
                        target_id: Some("e1".into()),
                        old_leaf_id: Some("e2".into()),
                        common_ancestor_id: None,
                        entries_to_summarize: Vec::new(),
                        user_wants_summary: false,
                        custom_instructions: None,
                        replace_instructions: false,
                        label: None,
                    },
                    signal,
                },
            )
            .await
            .unwrap();
        assert!(tree_without_summary.is_none());
    }

    #[tokio::test]
    async fn footer_status_emits_only_in_tui_mode_and_stays_silent_in_rpc_and_print() {
        for (mode, expect_status) in [
            (PresentationMode::Tui, true),
            (PresentationMode::Rpc, false),
            (PresentationMode::Print, false),
        ] {
            let service = make_service(30.0, 12.0);
            let bridge = Arc::new(RecordingBridge::default());
            let access = Arc::new(
                PiPluginContext::new(mode, PluginContextBinding::new())
                    .with_ui_bridge(bridge.clone()),
            );
            let runtime = PiRuntime::builder()
                .plugin(BudgetPlugin::new(service.clone()))
                .provider(ScriptedProviderPlugin::scripted([]))
                .agent_options(pi_agent::AgentOptions {
                    provider_id: "scripted".into(),
                    model_id: "test".into(),
                    ..Default::default()
                })
                .plugin_context(access)
                .build()
                .unwrap();
            let _session = AgentSession::create_ephemeral(runtime, AgentSessionOptions::default())
                .await
                .unwrap();
            let statuses = bridge.statuses.lock().unwrap();
            if expect_status {
                assert!(
                    statuses.iter().any(|(k, v)| k == "budget"
                        && v.as_deref().is_some_and(|s| s.contains("$12.0/$30")))
                );
            } else {
                assert!(
                    statuses.is_empty(),
                    "mode {mode:?} emitted unexpected status: {statuses:?}"
                );
            }
        }
    }
}
