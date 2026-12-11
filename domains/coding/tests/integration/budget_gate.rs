use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};

use axum::response::IntoResponse;
use pi_coding::{
    CodingDaemonSessionRunner, Config, Features, ProductSessionFactory, ProjectTrustService,
    jsonl_session_options,
};
use pi_core::{Message, StopReason};
use pi_daemon::{
    DaemonStore, DurableInbox, DurableOutbox, PairingService, PrivateDaemonDir, TIMER_CHANNEL_ID,
    TIMER_PRINCIPAL_ID,
};
use pi_plugin::SessionExecutionOrigin;
use pi_plugin::channel::{
    ChannelPrincipal, InboundEnvelope, InboundKind, OutboundLevel, ThreadKey,
};
use pi_plugin_budget::BudgetService;
use pi_session::{MultiSessionManager, PromptOutcome, SessionGenerationOverlay};
use pi_settings::{DefaultProjectTrust, SettingsManager};
use serde_json::{Value, json};

#[derive(Clone)]
enum MockReply {
    Text {
        content: String,
        prompt_tokens: u64,
        completion_tokens: u64,
    },
    ToolCall {
        call_id: String,
        name: String,
        arguments: Value,
        prompt_tokens: u64,
        completion_tokens: u64,
    },
}

type RequestHandler = Arc<dyn Fn(&Value) -> MockReply + Send + Sync>;

struct BudgetMockServer {
    base_url: String,
    captured: Arc<Mutex<Vec<Value>>>,
    task: tokio::task::JoinHandle<()>,
}

impl BudgetMockServer {
    async fn start(handler: impl Fn(&Value) -> MockReply + Send + Sync + 'static) -> Self {
        let captured = Arc::new(Mutex::new(Vec::new()));
        let handler: RequestHandler = Arc::new(handler);
        let app = axum::Router::new().route(
            "/v1/chat/completions",
            axum::routing::post({
                let captured = Arc::clone(&captured);
                let handler = Arc::clone(&handler);
                move |axum::Json(req): axum::Json<Value>| {
                    let captured = Arc::clone(&captured);
                    let handler = Arc::clone(&handler);
                    async move {
                        captured.lock().unwrap().push(req.clone());
                        let reply = handler(&req);
                        render_sse(reply)
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Self {
            base_url,
            captured,
            task,
        }
    }

    fn request_count(&self) -> usize {
        self.captured.lock().unwrap().len()
    }
}

impl Drop for BudgetMockServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn render_sse(reply: MockReply) -> impl IntoResponse {
    let (delta, finish_reason, prompt_tokens, completion_tokens) = match reply {
        MockReply::Text {
            content,
            prompt_tokens,
            completion_tokens,
        } => (
            json!({
                "role": "assistant",
                "content": content,
            }),
            "stop",
            prompt_tokens,
            completion_tokens,
        ),
        MockReply::ToolCall {
            call_id,
            name,
            arguments,
            prompt_tokens,
            completion_tokens,
        } => (
            json!({
                "role": "assistant",
                "tool_calls": [{
                    "index": 0,
                    "id": call_id,
                    "type": "function",
                    "function": {
                        "name": name,
                        "arguments": arguments.to_string(),
                    }
                }],
            }),
            "tool_calls",
            prompt_tokens,
            completion_tokens,
        ),
    };
    let chunk = json!({
        "id": "budget-test",
        "object": "chat.completion.chunk",
        "model": "priced-model",
        "choices": [{ "index": 0, "delta": delta, "finish_reason": null }]
    });
    let end = json!({
        "id": "budget-test",
        "object": "chat.completion.chunk",
        "model": "priced-model",
        "choices": [{ "index": 0, "delta": {}, "finish_reason": finish_reason }],
        "usage": {
            "prompt_tokens": prompt_tokens,
            "completion_tokens": completion_tokens,
            "total_tokens": prompt_tokens + completion_tokens,
        }
    });
    (
        [("content-type", "text/event-stream")],
        format!("data: {chunk}\n\ndata: {end}\n\ndata: [DONE]\n\n"),
    )
}

/// Rate: $1,000 per 1,000,000 tokens -> 1 token == $0.001 (so 650 tokens == $0.65, 400 tokens == $0.40).
fn write_priced_models_json(agent_dir: &Path, base_url: &str) {
    fs::create_dir_all(agent_dir).unwrap();
    fs::write(
        agent_dir.join("models.json"),
        json!({
            "providers": {
                "budget-fixture": {
                    "baseUrl": base_url,
                    "api": "openai-completions",
                    "apiKey": "fixture-key",
                    "models": [{
                        "id": "priced-model",
                        "contextWindow": 100000,
                        "maxTokens": 1024,
                        "cost": {
                            "input": 1000.0,
                            "output": 1000.0,
                            "cacheRead": 0.0,
                            "cacheWrite": 0.0
                        }
                    }]
                }
            }
        })
        .to_string(),
    )
    .unwrap();
}

/// Calendar-month rule starting 2025-01-01..2025-01-31 with `autoRenew: true`
/// so it automatically rolls to the active current calendar month on any wall-clock date.
fn write_budget_json(agent_dir: &Path, cycle_limit_usd: f64, window_limit_usd: f64) {
    fs::create_dir_all(agent_dir).unwrap();
    fs::write(
        agent_dir.join("budget.json"),
        json!({
            "enabled": true,
            "warnAt": 0.8,
            "global": {
                "start": "2025-01-01",
                "end": "2025-01-31",
                "autoRenew": true,
                "limitUsd": cycle_limit_usd,
                "window": {
                    "length": "7d",
                    "limitUsd": window_limit_usd
                }
            }
        })
        .to_string(),
    )
    .unwrap();
}

fn base_coding_config(cwd: &Path, agent_dir: &Path, subagents: bool) -> Config {
    let mut cfg = Config::new(cwd.to_path_buf(), agent_dir.to_path_buf());
    cfg.provider = "budget-fixture".to_owned();
    cfg.model = Some("priced-model".to_owned());
    cfg.offline = true;
    cfg.trust_override = Some(true);
    cfg.discover_extensions = false;
    cfg.load_mcp_config = false;
    let mut features = Features::none();
    features.subagents = subagents;
    cfg.features = features;
    cfg
}

fn build_product_manager(cfg: Config) -> MultiSessionManager {
    let agent_dir = cfg.agent_dir.clone();
    let (trust, _rx) = ProjectTrustService::new(
        &agent_dir,
        cfg.trust_override,
        false,
        DefaultProjectTrust::default(),
    )
    .unwrap();
    let settings = SettingsManager::new(&agent_dir);
    let factory = ProductSessionFactory::new(cfg, trust, settings);
    MultiSessionManager::new(factory)
}

fn extract_spawned_agent_id(messages: &[Value]) -> Option<String> {
    for msg in messages.iter().rev() {
        if msg.get("role").and_then(Value::as_str) == Some("tool") {
            let text = match msg.get("content") {
                Some(Value::String(s)) => s.clone(),
                Some(Value::Array(arr)) => arr
                    .iter()
                    .filter_map(|part| part.get("text").and_then(Value::as_str))
                    .collect::<Vec<_>>()
                    .join("\n"),
                _ => String::new(),
            };
            for line in text.lines() {
                if let Some(rest) = line.strip_prefix("Agent ID:") {
                    return Some(rest.trim().to_owned());
                }
            }
        }
    }
    None
}

#[tokio::test]
async fn subagent_and_parent_share_sqlite_budget_and_block_on_next_turn() {
    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path().join("project");
    let agent_dir = temp.path().join("agent");
    fs::create_dir_all(&cwd).unwrap();
    fs::create_dir_all(&agent_dir).unwrap();

    // Subagent costs $0.65 (650 tokens); parent spawn + wait + final turns cost $0.15 + $0.10 + $0.15 = $0.40 -> total $1.05 >= $1.00.
    let server = BudgetMockServer::start(|req| {
        let msgs = req
            .get("messages")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let serialized = serde_json::to_string(&msgs).unwrap_or_default();
        let is_child = serialized.contains("Collaboration identity: your exact agent id is");
        if is_child {
            return MockReply::Text {
                content: "subagent completed task".into(),
                prompt_tokens: 600,
                completion_tokens: 50,
            };
        }
        let tool_msgs_count = msgs
            .iter()
            .filter(|m| m.get("role").and_then(Value::as_str) == Some("tool"))
            .count();
        match tool_msgs_count {
            0 => MockReply::ToolCall {
                call_id: "call_spawn_1".into(),
                name: "spawn_agent".into(),
                arguments: json!({
                    "agent": "delegate",
                    "task": "run subagent task"
                }),
                prompt_tokens: 100,
                completion_tokens: 50,
            },
            1 => {
                let agent_id = extract_spawned_agent_id(&msgs).unwrap_or_else(|| {
                    panic!("expected Agent ID in spawn_agent output, got: {msgs:?}")
                });
                MockReply::ToolCall {
                    call_id: "call_wait_1".into(),
                    name: "wait_agent".into(),
                    arguments: json!({
                        "targets": [agent_id]
                    }),
                    prompt_tokens: 50,
                    completion_tokens: 50,
                }
            }
            _ => MockReply::Text {
                content: "parent finished after subagent".into(),
                prompt_tokens: 100,
                completion_tokens: 50,
            },
        }
    })
    .await;

    write_priced_models_json(&agent_dir, &server.base_url);
    write_budget_json(&agent_dir, 200.0, 1.00);
    fs::write(
        agent_dir.join("settings.json"),
        json!({
            "defaultTools": ["read", "bash", "edit", "write", "grep", "find", "ls"],
            "features": {
                "subagents": true
            }
        })
        .to_string(),
    )
    .unwrap();

    let manager = build_product_manager(base_coding_config(&cwd, &agent_dir, true));
    let parent = manager
        .create_session(jsonl_session_options(agent_dir.join("parent.jsonl")))
        .await
        .unwrap();

    let first_outcome = parent
        .current()
        .prompt("delegate work to subagent")
        .await
        .unwrap();
    assert!(matches!(first_outcome, PromptOutcome::Agent(_)));
    let requests_after_first = server.request_count();
    assert_eq!(requests_after_first, 4);

    // Inspect shared SQLite ledger via BudgetService: both `user` and `subagent` origins recorded ($1.05 total).
    let report = BudgetService::from_agent_dir(&agent_dir)
        .status_report()
        .unwrap();
    assert!(report.contains("[user]"), "report: {report}");
    assert!(report.contains("[subagent]"), "report: {report}");
    assert!(report.contains("$1.05"), "report: {report}");

    // Next turn in parent is blocked pre-flight before hitting provider!
    let PromptOutcome::Agent(parent_blocked) = parent
        .current()
        .prompt("another parent turn")
        .await
        .unwrap()
    else {
        panic!("expected Agent outcome");
    };
    assert_eq!(server.request_count(), requests_after_first);
    let parent_last = parent_blocked
        .new_messages
        .iter()
        .rev()
        .find_map(|m| match m {
            Message::Assistant(a) => Some(a),
            _ => None,
        })
        .unwrap();
    assert_eq!(parent_last.stop_reason, StopReason::Aborted);
    assert!(
        parent_last
            .error_message
            .as_deref()
            .unwrap_or("")
            .contains("Budget limit reached")
    );

    // An isolated subagent child session sharing the same manager / agent_dir is ALSO blocked pre-flight!
    let child = manager
        .create_session(
            jsonl_session_options(agent_dir.join("child-direct.jsonl")).overlay(
                SessionGenerationOverlay::new()
                    .with_execution_origin(SessionExecutionOrigin::Subagent),
            ),
        )
        .await
        .unwrap();
    let PromptOutcome::Agent(child_blocked) =
        child.current().prompt("child follow-up").await.unwrap()
    else {
        panic!("expected Agent outcome");
    };
    assert_eq!(server.request_count(), requests_after_first);
    let child_last = child_blocked
        .new_messages
        .iter()
        .rev()
        .find_map(|m| match m {
            Message::Assistant(a) => Some(a),
            _ => None,
        })
        .unwrap();
    assert_eq!(child_last.stop_reason, StopReason::Aborted);
    assert!(
        child_last
            .error_message
            .as_deref()
            .unwrap_or("")
            .contains("Budget limit reached")
    );

    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn live_slash_budget_command_unlocks_blocked_session_without_reload() {
    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path().join("project");
    let agent_dir = temp.path().join("agent");
    fs::create_dir_all(&cwd).unwrap();
    fs::create_dir_all(&agent_dir).unwrap();

    let server = BudgetMockServer::start(|_| MockReply::Text {
        content: "ok response".into(),
        prompt_tokens: 1_000,
        completion_tokens: 50,
    })
    .await;

    write_priced_models_json(&agent_dir, &server.base_url);
    write_budget_json(&agent_dir, 200.0, 1.00);

    let manager = build_product_manager(base_coding_config(&cwd, &agent_dir, false));
    let session = manager
        .create_session(jsonl_session_options(agent_dir.join("live.jsonl")))
        .await
        .unwrap();

    // Turn 1 spends $1.05, crossing $1.00 window limit.
    let _ = session.current().prompt("spend first").await.unwrap();
    assert_eq!(server.request_count(), 1);

    // Turn 2 is blocked pre-flight (0 extra provider calls).
    let PromptOutcome::Agent(blocked) = session.current().prompt("should block").await.unwrap()
    else {
        panic!("expected Agent outcome");
    };
    assert_eq!(server.request_count(), 1);
    assert!(
        blocked
            .new_messages
            .iter()
            .any(|m| matches!(m, Message::Assistant(a) if a.stop_reason == StopReason::Aborted))
    );

    // Run `/budget window 5.0` inside the live session WITHOUT calling `session.reload()`.
    let cmd = session
        .current()
        .prompt("/budget window 5.0")
        .await
        .unwrap();
    assert!(matches!(cmd, PromptOutcome::Handled));

    // Next prompt immediately succeeds!
    let PromptOutcome::Agent(unlocked) = session.current().prompt("now unlocked").await.unwrap()
    else {
        panic!("expected Agent outcome");
    };
    assert_eq!(server.request_count(), 2);
    assert!(
        unlocked
            .new_messages
            .iter()
            .any(|m| matches!(m, Message::Assistant(a) if a.stop_reason == StopReason::Stop))
    );

    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn compaction_is_cancelled_when_budget_exhausted_and_debited_when_allowed() {
    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path().join("project");
    let agent_dir = temp.path().join("agent");
    fs::create_dir_all(&cwd).unwrap();
    fs::create_dir_all(&agent_dir).unwrap();

    let server = BudgetMockServer::start(|_| MockReply::Text {
        content: "Detailed summary and response text with sufficient tokens for compaction.".into(),
        prompt_tokens: 300,
        completion_tokens: 100,
    })
    .await;

    write_priced_models_json(&agent_dir, &server.base_url);
    write_budget_json(&agent_dir, 200.0, 1.00);
    fs::write(
        agent_dir.join("settings.json"),
        json!({
            "compaction": {
                "enabled": false,
                "keepRecentTokens": 5
            }
        })
        .to_string(),
    )
    .unwrap();

    let manager = build_product_manager(base_coding_config(&cwd, &agent_dir, false));
    let session = manager
        .create_session(jsonl_session_options(agent_dir.join("compact.jsonl")))
        .await
        .unwrap();

    // Two turns spend $0.40 + $0.40 = $0.80 (still < $1.00).
    let _ = session
        .current()
        .prompt("first long discussion turn about budget architecture")
        .await
        .unwrap();
    let _ = session
        .current()
        .prompt("second long discussion turn about sqlite wal ledger")
        .await
        .unwrap();
    assert_eq!(server.request_count(), 2);

    // Manual compaction is allowed ($0.80 < $1.00) and debits `origin = "compaction"` into `budget.db`.
    let _compacted = session.current().compact(None).await.unwrap();
    let requests_after_compact = server.request_count();
    assert!(
        requests_after_compact >= 3,
        "expected compaction LLM request(s), got {requests_after_compact}"
    );

    let report = BudgetService::from_agent_dir(&agent_dir)
        .status_report()
        .unwrap();
    assert!(report.contains("[compaction]"), "report: {report}");

    // Raise window temporarily to add fresh post-compaction turns, then lower window back to $1.00 so budget is exhausted.
    let _ = session
        .current()
        .prompt("/budget window 10.0")
        .await
        .unwrap();
    let _ = session
        .current()
        .prompt("third long discussion turn after checkpoint so compaction has new messages")
        .await
        .unwrap();
    let _ = session
        .current()
        .prompt("fourth long discussion turn after checkpoint so compaction has new messages")
        .await
        .unwrap();
    let _ = session
        .current()
        .prompt("/budget window 1.0")
        .await
        .unwrap();
    let requests_before_blocked_compact = server.request_count();

    // Now exhausted (>= $1.00) with uncompacted messages: `session_before_compact` cancels with `SessionError::Cancelled` and 0 extra HTTP requests!
    let compact_blocked = session.current().compact(None).await;
    assert!(
        matches!(compact_blocked, Err(pi_session::SessionError::Cancelled(_))),
        "expected SessionError::Cancelled from BudgetPlugin::session_before_compact, got: {compact_blocked:?}"
    );
    assert_eq!(server.request_count(), requests_before_blocked_compact);

    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn daemon_budget_breach_sends_deduplicated_owner_digest_and_never_retries() {
    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path().join("repo");
    let agent_dir = temp.path().join("agent");
    fs::create_dir_all(&cwd).unwrap();
    fs::create_dir_all(&agent_dir).unwrap();

    // Cap is $0.00 (already at 100% breach before Wake 1).
    let server = BudgetMockServer::start(|_| {
        panic!("daemon must never call provider when budget is already exhausted")
    })
    .await;

    write_priced_models_json(&agent_dir, &server.base_url);
    write_budget_json(&agent_dir, 200.0, 0.0);
    fs::write(
        agent_dir.join("memory.json"),
        r#"{"version":1,"enabled":false}"#,
    )
    .unwrap();

    let daemon_dir = PrivateDaemonDir::open(&agent_dir).unwrap();
    let store = DaemonStore::open(&daemon_dir).unwrap();
    let pairing = PairingService::new(store.clone());
    let inbox = DurableInbox::new(store.clone(), pairing.clone());
    let outbox = DurableOutbox::new(store.clone(), pairing.clone());

    let owner_thread = ThreadKey::new("local-webhook", "dm-owner");
    pairing
        .bind_owner("local-webhook", "owner-alice", &owner_thread, true, 1_000)
        .unwrap();

    let cfg = base_coding_config(&cwd, &agent_dir, false);
    let runner = CodingDaemonSessionRunner::new(cfg, store).unwrap();

    // Run two consecutive background timer wakes while budget is exhausted.
    for (idx, ts_ms) in [(1, 2_000_i64), (2, 3_000_i64)] {
        let timer_thread = ThreadKey::new(TIMER_CHANNEL_ID, format!("job:job-{idx}"));
        inbox
            .admit_trusted(
                InboundEnvelope::new(
                    timer_thread,
                    ChannelPrincipal::new(TIMER_PRINCIPAL_ID).with_verified_owner(true),
                    InboundKind::TimerWake {
                        job_id: format!("job-{idx}"),
                        job_name: format!("nightly-{idx}"),
                        prompt: "run scheduled sweep".into(),
                        workspace_hint: None,
                        chain_depth: 0,
                    },
                )
                .with_dedupe_key(format!("wake-{idx}")),
                ts_ms,
            )
            .unwrap();
        let claim = inbox.claim_next_ready(ts_ms, 4).unwrap().unwrap();
        let _outcome = runner.execute_claim(claim).await.unwrap();
    }

    assert_eq!(server.request_count(), 0);
    let budget_digests: Vec<_> = outbox
        .list_records()
        .unwrap()
        .into_iter()
        .filter(|r| {
            r.level == OutboundLevel::Digest
                && r.target.as_ref() == Some(&owner_thread)
                && r.body.contains("Budget limit reached")
        })
        .collect();
    assert_eq!(
        budget_digests.len(),
        1,
        "expected exactly 1 deduplicated Digest budget alert across 2 wakes, got: {budget_digests:?}"
    );

    runner.shutdown().await.unwrap();
}

#[tokio::test]
async fn daemon_warn_threshold_enqueues_owner_digest_and_records_daemon_origin() {
    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path().join("repo");
    let agent_dir = temp.path().join("agent");
    fs::create_dir_all(&cwd).unwrap();
    fs::create_dir_all(&agent_dir).unwrap();

    // Wake 1 spends 850 tokens = $0.85 (crossing 80% warnAt of $1.00 window); Wake 2 spends 50 tokens = $0.05 ($0.90 total, still >= 80% so warn is latched).
    let call_idx = Arc::new(Mutex::new(0_u32));
    let server = BudgetMockServer::start({
        let call_idx = Arc::clone(&call_idx);
        move |_| {
            let mut g = call_idx.lock().unwrap();
            *g += 1;
            let tokens = if *g == 1 { 850 } else { 50 };
            MockReply::Text {
                content: "No urgent anomalies.".into(),
                prompt_tokens: tokens,
                completion_tokens: 0,
            }
        }
    })
    .await;

    write_priced_models_json(&agent_dir, &server.base_url);
    write_budget_json(&agent_dir, 200.0, 1.00);
    fs::write(
        agent_dir.join("memory.json"),
        r#"{"version":1,"enabled":false}"#,
    )
    .unwrap();

    let daemon_dir = PrivateDaemonDir::open(&agent_dir).unwrap();
    let store = DaemonStore::open(&daemon_dir).unwrap();
    let pairing = PairingService::new(store.clone());
    let inbox = DurableInbox::new(store.clone(), pairing.clone());
    let outbox = DurableOutbox::new(store.clone(), pairing.clone());

    let owner_thread = ThreadKey::new("local-webhook", "dm-owner");
    pairing
        .bind_owner("local-webhook", "owner-alice", &owner_thread, true, 1_000)
        .unwrap();

    let cfg = base_coding_config(&cwd, &agent_dir, false);
    let runner = CodingDaemonSessionRunner::new(cfg, store).unwrap();

    for (idx, ts_ms) in [(1, 2_000_i64), (2, 3_000_i64)] {
        let timer_thread = ThreadKey::new(TIMER_CHANNEL_ID, "job:monitor");
        inbox
            .admit_trusted(
                InboundEnvelope::new(
                    timer_thread,
                    ChannelPrincipal::new(TIMER_PRINCIPAL_ID).with_verified_owner(true),
                    InboundKind::TimerWake {
                        job_id: "monitor".into(),
                        job_name: "monitor".into(),
                        prompt: "check health".into(),
                        workspace_hint: None,
                        chain_depth: 0,
                    },
                )
                .with_dedupe_key(format!("warn-wake-{idx}")),
                ts_ms,
            )
            .unwrap();
        let claim = inbox.claim_next_ready(ts_ms, 4).unwrap().unwrap();
        let _ = runner.execute_claim(claim).await.unwrap();
    }

    assert_eq!(server.request_count(), 2);
    let warn_digests: Vec<_> = outbox
        .list_records()
        .unwrap()
        .into_iter()
        .filter(|r| {
            r.level == OutboundLevel::Digest
                && r.target.as_ref() == Some(&owner_thread)
                && r.body.contains("Budget warning")
        })
        .collect();
    assert_eq!(warn_digests.len(), 1);

    let report = BudgetService::from_agent_dir(&agent_dir)
        .status_report()
        .unwrap();
    assert!(report.contains("[daemon]"), "report: {report}");

    runner.shutdown().await.unwrap();
}
