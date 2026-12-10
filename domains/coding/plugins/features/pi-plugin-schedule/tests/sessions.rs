use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;

use async_trait::async_trait;
use pi_agent::AgentOptions;
use pi_core::{ModelId, ProviderId};
use pi_plugin::{PluginContext, PresentationMode};
use pi_plugin_schedule::{ScheduleOptions, SchedulePlugin};
use pi_runtime::PiRuntime;
use pi_session::{
    AgentSessionOptions, InMemorySessionRepository, MultiSessionManager, PiPluginContext,
    PiSession, PluginContextBinding, PreparedSessionGeneration, SessionError,
    SessionGenerationFactory, SessionGenerationRequest, SessionRepository,
};
use pi_test_support::{ScriptedProvider, ScriptedProviderPlugin, ScriptedTurn, raw_json_value};
use pi_workspace::{CreateSessionOptionsWorkspaceExt, WorkspaceSpec, workspace_environment};
use serde_json::{Value, json};

#[derive(Clone)]
struct Factory {
    agent_dir: PathBuf,
    binding: PluginContextBinding,
    providers: Arc<Mutex<Vec<Arc<ScriptedProvider>>>>,
    child_turn: ScriptedTurn,
    parent_turn: ScriptedTurn,
    fail: Arc<AtomicBool>,
    trusted: bool,
    daemon_socket_probe: Option<PathBuf>,
}

impl Factory {
    fn new(agent_dir: PathBuf, child_turn: ScriptedTurn) -> Self {
        Self {
            agent_dir,
            binding: PluginContextBinding::new(),
            providers: Arc::default(),
            child_turn,
            parent_turn: ScriptedTurn::Text("parent response".into()),
            fail: Arc::default(),
            trusted: true,
            daemon_socket_probe: None,
        }
    }
}

#[async_trait]
impl SessionGenerationFactory for Factory {
    fn session_registered(&self, session: &PiSession) {
        self.binding.bind(session.clone());
    }

    async fn prepare_generation(
        &self,
        request: SessionGenerationRequest,
    ) -> Result<PreparedSessionGeneration, SessionError> {
        if self.fail.load(Ordering::SeqCst) {
            return Err(SessionError::Runtime("candidate rejected".into()));
        }
        let child = request.initial_state.is_some();
        let workspace = pi_workspace::decode_workspace_from_header_parts(
            request.header_metadata.as_deref(),
            &request.header_wire_fields,
        )
        .map_err(|error| SessionError::Runtime(error.to_string()))?
        .unwrap_or_else(|| WorkspaceSpec::from_cwd(&self.agent_dir));
        let cwd = workspace.cwd().to_path_buf();
        let provider = ScriptedProviderPlugin::scripted(if child {
            vec![self.child_turn.clone()]
        } else {
            vec![
                self.parent_turn.clone(),
                ScriptedTurn::Text("scheduled".into()),
            ]
        });
        self.providers.lock().unwrap().push(provider.provider());
        let context = Arc::new(PiPluginContext::new(
            PresentationMode::Print,
            self.binding.clone(),
        ));
        let access: Arc<dyn PluginContext> = context.clone();
        let mut options = ScheduleOptions::new(&cwd, &self.agent_dir, self.trusted);
        if let Some(ref probe) = self.daemon_socket_probe {
            options = options.with_daemon_socket_probe(probe.clone());
        }
        let builder = PiRuntime::builder()
            .env(workspace_environment(workspace))
            .plugin_context(access)
            .provider(provider)
            .system_prompt(pi_runtime::SystemPrompt::Final(
                "Test assistant".to_string(),
            ))
            .plugin_factory({
                let options = options.clone();
                move || SchedulePlugin::new(options.clone())
            })
            .agent_options(AgentOptions {
                provider_id: ProviderId::new("scripted"),
                model_id: ModelId::new("test"),
                active_tools: vec!["schedule".into()],
                ..AgentOptions::default()
            });
        let runtime = request.generation_overlay.apply_to(builder).build()?;
        let session_options = AgentSessionOptions::default();
        Ok(PreparedSessionGeneration::new(runtime, session_options)
            .bind_session(move |session| context.bind_generation_session(session)))
    }
}

fn database(agent_dir: &Path) -> Value {
    serde_json::from_slice(&std::fs::read(agent_dir.join("schedule/jobs.json")).unwrap()).unwrap()
}

async fn wait_until(mut predicate: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while !predicate() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("scheduler did not reach the expected state");
}

async fn create(root: &PiSession, extras: Value) {
    let mut job =
        json!({"name":"check", "prompt":"inspect build 42", "schedule":"in 1s", "notify":false});
    job.as_object_mut()
        .unwrap()
        .extend(extras.as_object().unwrap().clone());
    root.current()
        .prompt(format!("/schedule create {job}"))
        .await
        .unwrap();
}

fn deferred_options(cwd: &Path) -> pi_session::CreateSessionOptions {
    let repo = InMemorySessionRepository::new();
    let spec = repo
        .create_backend_spec(&format!("schedule-{}", uuid::Uuid::now_v7()))
        .expect("in-memory session backend spec");
    pi_session::CreateSessionOptions::backend_spec(spec)
        .with_cwd(cwd)
        .unwrap()
}

#[tokio::test]
async fn tool_creation_and_provider_failure_are_recorded() {
    let directory = tempfile::tempdir().unwrap();
    let agent_dir = directory.path().join("agent");
    let mut factory = Factory::new(
        agent_dir.clone(),
        ScriptedTurn::Error("provider unavailable".into()),
    );
    factory.parent_turn = ScriptedTurn::ToolCalls(vec![pi_core::ToolCall::new(
        pi_core::ToolCallId::new("schedule-1"),
        "schedule",
        raw_json_value(
            &json!({"action":"create","name":"watch","schedule":"in 1s","prompt":"inspect", "notify":false}),
        ),
    )]);
    let manager = MultiSessionManager::new(factory);
    let root = manager
        .create_session(deferred_options(directory.path()))
        .await
        .unwrap();
    root.current().prompt("Schedule a check").await.unwrap();
    wait_until(|| database(&agent_dir)["runs"][0]["status"] == "failed").await;
    assert!(
        database(&agent_dir)["runs"][0]["error"]
            .as_str()
            .unwrap()
            .contains("provider unavailable")
    );
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn due_jobs_wait_for_foreground_work_to_settle() {
    let directory = tempfile::tempdir().unwrap();
    let agent_dir = directory.path().join("agent");
    let mut factory = Factory::new(
        agent_dir.clone(),
        ScriptedTurn::Text("background done".into()),
    );
    factory.parent_turn = ScriptedTurn::WaitForAbort;
    let providers = factory.providers.clone();
    let manager = MultiSessionManager::new(factory);
    let root = manager
        .create_session(deferred_options(directory.path()))
        .await
        .unwrap();
    create(&root, json!({})).await;
    let foreground = tokio::spawn({
        let session = root.current();
        async move { session.prompt("foreground work").await }
    });
    wait_until(|| !providers.lock().unwrap()[0].requests().is_empty()).await;
    tokio::time::sleep(Duration::from_millis(2100)).await;
    assert!(database(&agent_dir)["runs"].as_array().unwrap().is_empty());
    root.abort();
    foreground.await.unwrap().unwrap();
    wait_until(|| database(&agent_dir)["runs"][0]["status"] == "completed").await;
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn scheduled_work_uses_fresh_session_and_never_reaches_parent_or_recurses() {
    let directory = tempfile::tempdir().unwrap();
    let agent_dir = directory.path().join("agent");
    let factory = Factory::new(agent_dir.clone(), ScriptedTurn::Text("build passed".into()));
    let providers = factory.providers.clone();
    let manager = MultiSessionManager::new(factory);
    let root = manager
        .create_session(deferred_options(directory.path()))
        .await
        .unwrap();
    let other = manager
        .create_session(deferred_options(directory.path()))
        .await
        .unwrap();
    create(&root, json!({})).await;
    wait_until(|| {
        database(&agent_dir)["runs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|run| run["status"] == "completed")
    })
    .await;
    let db = database(&agent_dir);
    assert_eq!(db["runs"].as_array().unwrap().len(), 1);
    assert_eq!(db["runs"][0]["output"], "build passed");
    assert!(db["runs"][0]["session_id"].as_str().is_some());
    assert!(!root.current().history().is_materialized());
    assert!(!other.current().history().is_materialized());
    let providers = providers.lock().unwrap().clone();
    assert_eq!(
        providers.iter().map(|p| p.requests().len()).sum::<usize>(),
        1
    );
    let request = providers.iter().flat_map(|p| p.requests()).next().unwrap();
    assert_eq!(request.messages.len(), 1);
    let serialized = serde_json::to_string(&request.messages).unwrap();
    assert!(serialized.contains("inspect build 42"));
    assert!(!serialized.contains("schedule create"));
    assert!(request.tools.iter().all(|tool| tool.name != "schedule"));
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn successful_reload_cancels_active_work_and_does_not_replay_once() {
    let directory = tempfile::tempdir().unwrap();
    let agent_dir = directory.path().join("agent");
    let factory = Factory::new(agent_dir.clone(), ScriptedTurn::WaitForAbort);
    let providers = factory.providers.clone();
    let manager = MultiSessionManager::new(factory);
    let root = manager
        .create_session(deferred_options(directory.path()))
        .await
        .unwrap();
    create(&root, json!({})).await;
    wait_until(|| {
        providers
            .lock()
            .unwrap()
            .iter()
            .any(|p| !p.requests().is_empty())
    })
    .await;
    tokio::time::timeout(Duration::from_secs(8), root.reload())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(database(&agent_dir)["runs"][0]["status"], "aborted");
    assert_eq!(database(&agent_dir)["jobs"][0]["enabled"], false);
    assert!(!root.current().history().is_materialized());
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn failed_reload_keeps_old_scheduler_and_timeout_is_recorded() {
    let directory = tempfile::tempdir().unwrap();
    let agent_dir = directory.path().join("agent");
    let factory = Factory::new(agent_dir.clone(), ScriptedTurn::WaitForAbort);
    let fail = factory.fail.clone();
    let providers = factory.providers.clone();
    let manager = MultiSessionManager::new(factory);
    let root = manager
        .create_session(deferred_options(directory.path()))
        .await
        .unwrap();
    create(&root, json!({"timeout_seconds":2})).await;
    wait_until(|| {
        providers
            .lock()
            .unwrap()
            .iter()
            .any(|p| !p.requests().is_empty())
    })
    .await;
    fail.store(true, Ordering::SeqCst);
    assert!(root.reload().await.is_err());
    fail.store(false, Ordering::SeqCst);
    wait_until(|| database(&agent_dir)["runs"][0]["status"] == "timed_out").await;
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn schedules_survive_quit_and_untrusted_project_store_is_ignored() {
    let directory = tempfile::tempdir().unwrap();
    let agent_dir = directory.path().join("agent");
    let factory = Factory::new(agent_dir.clone(), ScriptedTurn::Text("restarted".into()));
    let manager = MultiSessionManager::new(factory.clone());
    let root = manager
        .create_session(deferred_options(directory.path()))
        .await
        .unwrap();
    create(&root, json!({"paused":true})).await;
    let id = database(&agent_dir)["jobs"][0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    manager.shutdown().await.unwrap();
    let mut factory = factory;
    factory.trusted = false;
    std::fs::create_dir_all(directory.path().join(".pi/schedule")).unwrap();
    std::fs::write(
        directory.path().join(".pi/schedule/jobs.json"),
        "invalid JSON that must not be read",
    )
    .unwrap();
    let manager = MultiSessionManager::new(factory);
    let root = manager
        .create_session(deferred_options(directory.path()))
        .await
        .unwrap();
    assert!(
        root.current()
            .prompt("/schedule list project")
            .await
            .is_err()
    );
    root.current()
        .prompt(format!("/schedule run_now {id}"))
        .await
        .unwrap();
    wait_until(|| database(&agent_dir)["runs"][0]["status"] == "completed").await;
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn shutdown_while_child_is_running_finishes_without_manager_gate_deadlock() {
    let directory = tempfile::tempdir().unwrap();
    let agent_dir = directory.path().join("agent");
    let factory = Factory::new(agent_dir.clone(), ScriptedTurn::WaitForAbort);
    let providers = factory.providers.clone();
    let manager = MultiSessionManager::new(factory);
    let root = manager
        .create_session(deferred_options(directory.path()))
        .await
        .unwrap();
    create(&root, json!({})).await;
    wait_until(|| {
        providers
            .lock()
            .unwrap()
            .iter()
            .any(|p| !p.requests().is_empty())
    })
    .await;
    tokio::time::timeout(Duration::from_secs(8), manager.shutdown())
        .await
        .unwrap()
        .unwrap();
    assert_ne!(database(&agent_dir)["runs"][0]["status"], "running");
}

#[derive(Clone)]
struct BackgroundFactory {
    agent_dir: PathBuf,
    binding: PluginContextBinding,
    providers: Arc<Mutex<Vec<Arc<ScriptedProvider>>>>,
    tool_calls: Vec<pi_core::ToolCall>,
    chain_depth: Option<u32>,
    origin: pi_plugin::SessionExecutionOrigin,
}

#[async_trait]
impl SessionGenerationFactory for BackgroundFactory {
    fn session_registered(&self, session: &PiSession) {
        self.binding.bind(session.clone());
    }

    async fn prepare_generation(
        &self,
        request: SessionGenerationRequest,
    ) -> Result<PreparedSessionGeneration, SessionError> {
        let workspace = pi_workspace::decode_workspace_from_header_parts(
            request.header_metadata.as_deref(),
            &request.header_wire_fields,
        )
        .map_err(|error| SessionError::Runtime(error.to_string()))?
        .unwrap_or_else(|| WorkspaceSpec::from_cwd(&self.agent_dir));
        let cwd = workspace.cwd().to_path_buf();
        let provider = ScriptedProviderPlugin::scripted(vec![
            ScriptedTurn::ToolCalls(self.tool_calls.clone()),
            ScriptedTurn::Text("background turn settled".into()),
        ]);
        self.providers.lock().unwrap().push(provider.provider());
        let context = Arc::new(PiPluginContext::new(
            PresentationMode::Print,
            self.binding.clone(),
        ));
        let access: Arc<dyn PluginContext> = context.clone();
        let options = ScheduleOptions::new(&cwd, &self.agent_dir, true);
        let mut env = workspace_environment(workspace);
        if let Some(depth) = self.chain_depth {
            env = env
                .with_metadata(pi_plugin_schedule::FOLLOW_UP_DEPTH_METADATA_KEY, &depth)
                .expect("serialize followup-depth metadata");
        }
        let builder = PiRuntime::builder()
            .execution_origin(self.origin)
            .env(env)
            .plugin_context(access)
            .provider(provider)
            .system_prompt(pi_runtime::SystemPrompt::Final(
                "Background daemon assistant".to_string(),
            ))
            .plugin_factory(move || SchedulePlugin::new(options.clone()))
            .agent_options(AgentOptions {
                provider_id: ProviderId::new("scripted"),
                model_id: ModelId::new("test"),
                active_tools: vec!["schedule".into()],
                ..AgentOptions::default()
            });
        let runtime = request.generation_overlay.apply_to(builder).build()?;
        Ok(
            PreparedSessionGeneration::new(runtime, AgentSessionOptions::default())
                .bind_session(move |session| context.bind_generation_session(session)),
        )
    }
}

async fn run_background_schedule_calls(
    cwd: &Path,
    agent_dir: &Path,
    chain_depth: Option<u32>,
    calls: Vec<(&str, Value)>,
) -> Vec<pi_core::ToolResultMessage> {
    let tool_calls = calls
        .into_iter()
        .map(|(id, args)| {
            pi_core::ToolCall::new(
                pi_core::ToolCallId::new(id),
                "schedule",
                raw_json_value(&args),
            )
        })
        .collect();
    let providers = Arc::new(Mutex::new(Vec::new()));
    let factory = BackgroundFactory {
        agent_dir: agent_dir.to_path_buf(),
        binding: PluginContextBinding::new(),
        providers: providers.clone(),
        tool_calls,
        chain_depth,
        origin: pi_plugin::SessionExecutionOrigin::Subagent,
    };
    let manager = MultiSessionManager::new(factory);
    let session = manager
        .create_session(
            deferred_options(cwd).overlay(
                pi_session::SessionGenerationOverlay::new()
                    .with_execution_origin(pi_plugin::SessionExecutionOrigin::Subagent),
            ),
        )
        .await
        .expect("create background session");
    session
        .current()
        .prompt("background wake")
        .await
        .expect("run background wake prompt");
    let requests = providers.lock().unwrap()[0].requests();
    assert_eq!(requests.len(), 2, "expected tool-call turn + settle turn");
    let results = requests[1]
        .messages
        .iter()
        .filter_map(|message| match message {
            pi_core::Message::ToolResult(result) => Some((**result).clone()),
            _ => None,
        })
        .collect();
    manager
        .shutdown()
        .await
        .expect("shutdown background manager");
    results
}

fn tool_result_text(result: &pi_core::ToolResultMessage) -> String {
    result
        .content
        .iter()
        .filter_map(|block| match block {
            pi_core::ContentBlock::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test]
async fn background_session_allows_bounded_one_shot_follow_up_but_rejects_recurring_and_excess_depth()
 {
    let directory = tempfile::tempdir().unwrap();
    let agent_dir = directory.path().join("agent");

    // 1. Depths 0..8 succeed with one-shot `in 60s` and persist `chain_depth + 1`
    //    (depth 0 omits metadata on the first call to verify missing metadata defaults to 0).
    for depth in 0..8_u32 {
        let env_depth = if depth == 0 { None } else { Some(depth) };
        let results = run_background_schedule_calls(
            directory.path(),
            &agent_dir,
            env_depth,
            vec![(
                &format!("fu-{depth}"),
                json!({
                    "action": "follow_up",
                    "name": format!("recheck-{depth}"),
                    "prompt": "verify rollout health",
                    "schedule": "in 60s"
                }),
            )],
        )
        .await;
        assert_eq!(results.len(), 1);
        assert!(
            !results[0].is_error,
            "depth {depth} follow_up `in 60s` should succeed, got error: {}",
            tool_result_text(&results[0])
        );
        let db = database(&agent_dir);
        let jobs = db["jobs"].as_array().unwrap();
        assert_eq!(jobs.len(), (depth + 1) as usize);
        assert_eq!(jobs[depth as usize]["chain_depth"], json!(depth + 1));
    }

    // 2. Reject `< 30s` floor, recurring `follow_up`, and `create` (cron / every / one-shot) in non-User origin.
    let invalid_results = run_background_schedule_calls(
        directory.path(),
        &agent_dir,
        Some(2),
        vec![
            (
                "too-short",
                json!({
                    "action": "follow_up",
                    "name": "fast-poll",
                    "prompt": "poll",
                    "schedule": "in 5s"
                }),
            ),
            (
                "followup-cron",
                json!({
                    "action": "follow_up",
                    "name": "cron-in-followup",
                    "prompt": "poll",
                    "schedule": "0 9 * * *"
                }),
            ),
            (
                "followup-every",
                json!({
                    "action": "follow_up",
                    "name": "every-in-followup",
                    "prompt": "poll",
                    "schedule": "every 5m"
                }),
            ),
            (
                "create-cron",
                json!({
                    "action": "create",
                    "name": "bg-cron",
                    "prompt": "poll",
                    "schedule": "0 9 * * *"
                }),
            ),
            (
                "create-every",
                json!({
                    "action": "create",
                    "name": "bg-every",
                    "prompt": "poll",
                    "schedule": "every 5m"
                }),
            ),
        ],
    )
    .await;
    assert_eq!(invalid_results.len(), 5);
    for result in &invalid_results {
        assert!(
            result.is_error,
            "call {} should fail in background session, got: {}",
            result.tool_call_id.as_str(),
            tool_result_text(result)
        );
    }
    assert!(
        tool_result_text(&invalid_results[0]).contains("30"),
        "short delay failure should cite 30s floor, got: {}",
        tool_result_text(&invalid_results[0])
    );

    // 3. Depth 8 (== max_chain_depth) fails with max-depth escalation guidance.
    let overflow_results = run_background_schedule_calls(
        directory.path(),
        &agent_dir,
        Some(8),
        vec![(
            "depth-8",
            json!({
                "action": "follow_up",
                "name": "unbounded-loop",
                "prompt": "poll again",
                "schedule": "in 60s"
            }),
        )],
    )
    .await;
    assert_eq!(overflow_results.len(), 1);
    assert!(
        overflow_results[0].is_error,
        "depth 8 must be rejected at max_chain_depth=8"
    );
    let overflow_msg = tool_result_text(&overflow_results[0]).to_ascii_lowercase();
    assert!(
        overflow_msg.contains("8")
            && (overflow_msg.contains("escalate") || overflow_msg.contains("human")),
        "max-depth error should include depth and human/escalation guidance, got: {overflow_msg}"
    );
    assert_eq!(
        database(&agent_dir)["jobs"].as_array().unwrap().len(),
        8,
        "rejected calls must not persist extra jobs"
    );

    // 4. `claim_due_jobs` claims all 8 due follow-up jobs once, holds per-job OS locks, and records completion.
    let future_ms = pi_utils::time::unix_timestamp_ms() + 120_000;
    let claims = pi_plugin_schedule::claim_due_jobs(&agent_dir.join("schedule"), future_ms)
        .expect("claim due follow-up jobs");
    assert_eq!(claims.len(), 8);
    let mut depths: Vec<u32> = claims.iter().map(|claim| claim.job.chain_depth).collect();
    depths.sort_unstable();
    assert_eq!(depths, vec![1, 2, 3, 4, 5, 6, 7, 8]);
    assert!(
        pi_plugin_schedule::claim_due_jobs(&agent_dir.join("schedule"), future_ms + 1_000)
            .expect("second claim while locks held")
            .is_empty(),
        "held claims must prevent double-claiming"
    );
    for claim in claims {
        claim
            .finish(
                pi_plugin_schedule::Status::Completed,
                future_ms + 2_000,
                Some("daemon-session-1".into()),
                "all healthy".into(),
                None,
            )
            .expect("finish claim");
    }
    assert_eq!(database(&agent_dir)["runs"].as_array().unwrap().len(), 8);
}

#[cfg(unix)]
#[tokio::test]
async fn foreground_scheduler_yields_when_live_daemon_socket_answers() {
    let directory = tempfile::tempdir().unwrap();
    let agent_dir = directory.path().join("agent");
    let sock_path = directory.path().join("d.sock");
    let listener = tokio::net::UnixListener::bind(&sock_path).expect("bind live daemon.sock");
    let accept_task = tokio::spawn(async move {
        let mut accepted = 0_usize;
        while let Ok((stream, _)) = listener.accept().await {
            drop(stream);
            accepted += 1;
        }
        accepted
    });

    let mut factory = Factory::new(
        agent_dir.clone(),
        ScriptedTurn::Text("foreground fallback executed".into()),
    );
    factory.daemon_socket_probe = Some(sock_path.clone());
    let manager = MultiSessionManager::new(factory);
    let root = manager
        .create_session(deferred_options(directory.path()))
        .await
        .unwrap();

    create(&root, json!({})).await;
    tokio::time::sleep(Duration::from_millis(2200)).await;
    assert!(
        database(&agent_dir)["runs"].as_array().unwrap().is_empty(),
        "foreground scheduler must yield while live daemon socket accepts connections"
    );
    assert_eq!(database(&agent_dir)["jobs"][0]["enabled"], true);

    // Stop the live listener while leaving the stale socket file on disk: reloading
    // must detect `ConnectionRefused` and allow foreground scheduling to take over.
    accept_task.abort();
    let _ = accept_task.await;
    root.reload().await.unwrap();
    wait_until(|| {
        database(&agent_dir)["runs"]
            .as_array()
            .unwrap()
            .first()
            .is_some_and(|run| run["status"] == "completed")
    })
    .await;
    manager.shutdown().await.unwrap();
}
