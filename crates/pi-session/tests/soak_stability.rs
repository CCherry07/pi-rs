//! Multi-hundred / 1,000-turn soak stability test exercising streaming deltas,
//! parallel tools, tool panics, periodic compactions, generation reloads, and
//! open file-descriptor leak checks.

use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use pi_agent::AgentOptions;
use pi_core::{
    ContentBlock, Message, ModelSpec, PluginId, StopReason, ToolCall, ToolExecutionMode,
    ToolResult, ToolSpec,
};
use pi_plugin::{
    Plugin, RegisterContext, SessionBeforeCompactEvent, SessionBeforeCompactResult,
    SessionPluginContext, Tool, ToolContext, ToolError, ToolUpdateSink,
};
use pi_runtime::PiRuntime;
use pi_session::{
    AgentSessionOptions, AutoRetrySettings, CompactionEntry, CompactionSettings,
    CreateSessionOptions, InMemorySessionRepository, MultiSessionManager, PluginError,
    PreparedSessionGeneration, SessionError, SessionGenerationFactory, SessionGenerationRequest,
    SessionRepository, decode_jsonl_bytes,
};
use pi_test_support::{ScriptedProviderPlugin, ScriptedTurn};
use serde_json::json;
use serde_json::value::RawValue;

struct SoakCatalog;

#[pi_plugin::provider_plugin]
impl pi_plugin::ProviderPlugin for SoakCatalog {
    fn id(&self) -> PluginId {
        PluginId::new("soak-catalog")
    }

    fn register(
        &self,
        context: &mut pi_plugin::ProviderRegisterContext<'_>,
    ) -> pi_plugin::Result<()> {
        let mut model = ModelSpec::new("scripted", "test", "Test", "scripted");
        model.context_window = 100_000;
        model.max_tokens = 256;
        context.register_model(model)
    }
}

struct ChaosEchoTool;

#[async_trait::async_trait]
impl Tool for ChaosEchoTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            output_schema: None,
            constrained_sampling: None,
            name: "chaos_echo".to_string(),
            label: "chaos_echo".to_string(),
            description: "Echoes text or panics when requested".to_string(),
            parameters: Arc::from(
                serde_json::value::to_raw_value(&json!({ "type": "object" })).unwrap(),
            ),
            execution_mode: ToolExecutionMode::Parallel,
            prompt_snippet: None,
            prompt_guidelines: Vec::new(),
        }
    }

    async fn execute(
        &self,
        _context: ToolContext,
        _tool_call_id: pi_core::ToolCallId,
        input: Arc<RawValue>,
        _updates: ToolUpdateSink,
    ) -> Result<ToolResult, ToolError> {
        let val: serde_json::Value = serde_json::from_str(input.get()).unwrap_or_default();
        if val.get("panic").and_then(serde_json::Value::as_bool) == Some(true) {
            tokio::task::yield_now().await;
            panic!("simulated intermittent tool panic");
        }
        Ok(ToolResult::text(
            val.get("text")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("ok"),
        ))
    }
}

struct SoakPlugin {
    compactions: Arc<AtomicUsize>,
}

#[pi_plugin::plugin]
impl Plugin for SoakPlugin {
    fn id(&self) -> PluginId {
        PluginId::new("soak-plugin")
    }

    fn register(&self, context: &mut RegisterContext<'_>) -> pi_plugin::Result<()> {
        context.register_tool(Arc::new(ChaosEchoTool))
    }

    async fn session_before_compact(
        &self,
        _context: &SessionPluginContext,
        event: &SessionBeforeCompactEvent,
    ) -> Result<Option<SessionBeforeCompactResult>, PluginError> {
        let idx = self.compactions.fetch_add(1, Ordering::SeqCst) + 1;
        Ok(Some(SessionBeforeCompactResult {
            cancel: false,
            compaction: Some(CompactionEntry {
                first_kept_entry_id: None,
                from_hook: None,
                system_message: None,
                retained_entry_ids: Vec::new(),
                summary: format!("soak checkpoint #{idx}"),
                retained_tail: event.preparation.retained_tail.clone(),
                tokens_before: event.preparation.tokens_before,
                details: None,
                usage: None,
            }),
        }))
    }
}

struct SoakFactory {
    generations_built: Arc<AtomicUsize>,
    compactions: Arc<AtomicUsize>,
    turns_per_generation: usize,
}

impl SoakFactory {
    fn build_turns(&self, count: usize) -> Vec<ScriptedTurn> {
        let mut turns = Vec::with_capacity(count * 2);
        for idx in 0..count {
            if idx % 3 == 0 {
                let trigger_panic = idx % 9 == 0;
                turns.push(ScriptedTurn::ToolCalls(vec![
                    ToolCall::new(
                        format!("soak-call-{idx}-a"),
                        "chaos_echo",
                        Arc::from(
                            serde_json::value::to_raw_value(&json!({
                                "text": format!("ok-{idx}"),
                                "panic": trigger_panic
                            }))
                            .unwrap(),
                        ),
                    ),
                    ToolCall::new(
                        format!("soak-call-{idx}-b"),
                        "chaos_echo",
                        Arc::from(
                            serde_json::value::to_raw_value(&json!({
                                "text": format!("sibling-{idx}"),
                                "panic": false
                            }))
                            .unwrap(),
                        ),
                    ),
                ]));
                turns.push(ScriptedTurn::Text(format!("completed tool turn {idx}")));
            } else {
                turns.push(ScriptedTurn::Text(format!("steady response {idx}")));
            }
        }
        turns
    }
}

#[async_trait::async_trait]
impl SessionGenerationFactory for SoakFactory {
    async fn prepare_generation(
        &self,
        request: SessionGenerationRequest,
    ) -> Result<PreparedSessionGeneration, SessionError> {
        self.generations_built.fetch_add(1, Ordering::SeqCst);
        let runtime = request
            .generation_overlay
            .apply_to(PiRuntime::builder())
            .provider(ScriptedProviderPlugin::scripted(
                self.build_turns(self.turns_per_generation),
            ))
            .provider(SoakCatalog)
            .plugin(SoakPlugin {
                compactions: Arc::clone(&self.compactions),
            })
            .agent_options(AgentOptions {
                provider_id: "scripted".into(),
                model_id: "test".into(),
                active_tools: vec!["chaos_echo".into()],
                ..AgentOptions::default()
            })
            .build()?;
        Ok(PreparedSessionGeneration::new(
            runtime,
            AgentSessionOptions::default()
                .context_window(100_000)
                .compaction(CompactionSettings {
                    reserve_tokens: 100,
                    keep_recent_tokens: 200,
                    ..CompactionSettings::default()
                })
                .retry(AutoRetrySettings {
                    enabled: false,
                    ..AutoRetrySettings::default()
                }),
        ))
    }
}

fn open_file_descriptor_count() -> Option<usize> {
    #[cfg(unix)]
    {
        for candidate in ["/proc/self/fd", "/dev/fd"] {
            if let Ok(entries) = fs::read_dir(Path::new(candidate)) {
                return Some(entries.count());
            }
        }
        None
    }
    #[cfg(not(unix))]
    {
        None
    }
}

fn assert_paired_messages(messages: &[Message]) {
    let mut pending = HashSet::new();
    for message in messages {
        match message {
            Message::ToolResult(res) => {
                pending.remove(res.tool_call_id.as_str());
            }
            Message::Assistant(asst) => {
                assert!(
                    pending.is_empty(),
                    "dangling tool_calls before assistant message: {pending:?}"
                );
                if !matches!(asst.stop_reason, StopReason::Error | StopReason::Aborted) {
                    for block in &asst.content {
                        if let ContentBlock::ToolCall(call) = block {
                            pending.insert(call.id.as_str().to_string());
                        }
                    }
                }
            }
            _ => {
                assert!(
                    pending.is_empty(),
                    "dangling tool_calls before non-tool message: {pending:?}"
                );
            }
        }
    }
    assert!(
        pending.is_empty(),
        "dangling tool_calls at end: {pending:?}"
    );
}

#[tokio::test]
async fn long_running_session_with_tool_panics_compactions_and_reloads_does_not_leak_fds_or_corrupt_history()
 {
    let total_turns: usize = std::env::var("PI_SOAK_TURNS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(100)
        .max(30);

    let repo = InMemorySessionRepository::new();
    let generations_built = Arc::new(AtomicUsize::new(0));
    let compactions = Arc::new(AtomicUsize::new(0));

    let manager = MultiSessionManager::new(SoakFactory {
        generations_built: Arc::clone(&generations_built),
        compactions: Arc::clone(&compactions),
        turns_per_generation: total_turns + 16,
    });

    let session = manager
        .create_session(CreateSessionOptions::backend_spec(
            repo.create_backend_spec("soak").unwrap(),
        ))
        .await
        .unwrap();

    let mut warmup_fds = None;
    for turn in 1..=total_turns {
        session
            .current()
            .prompt(format!("soak prompt #{turn}"))
            .await
            .unwrap();

        if turn == 20 {
            warmup_fds = open_file_descriptor_count();
        }
        if turn % 25 == 0 {
            let _ = session.current().compact(None).await;
            session.reload().await.unwrap();
        }
    }

    if let (Some(before), Some(after)) = (warmup_fds, open_file_descriptor_count()) {
        assert!(
            after <= before.saturating_add(12),
            "file descriptor leak detected across {total_turns} turns: warmup={before}, final={after}"
        );
    }

    assert!(generations_built.load(Ordering::SeqCst) > total_turns / 25);
    assert!(compactions.load(Ordering::SeqCst) >= 1);

    let live_snapshot = session.current().snapshot();
    assert_paired_messages(&live_snapshot.agent.messages);
    manager.close_session(&session).await.unwrap();

    // Reopen persisted journal and verify both repository state and JSONL replay have zero dangling tool calls.
    let reopened = repo.open("soak").unwrap();
    let ctx = reopened.context().unwrap();
    assert_paired_messages(&ctx.provider_messages());
    assert_paired_messages(&ctx.runtime_messages());
    let decoded = decode_jsonl_bytes(Arc::from(reopened.encode_jsonl().unwrap().into_bytes()))
        .unwrap()
        .into_document();
    let decoded_ctx = decoded.context().unwrap();
    assert_paired_messages(&decoded_ctx.provider_messages());
    assert_paired_messages(&decoded_ctx.runtime_messages());
}
