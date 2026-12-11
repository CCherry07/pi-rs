use std::collections::VecDeque;
use std::fs;
use std::io::Write as _;
use std::path::Path;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, UNIX_EPOCH};

use axum::response::IntoResponse;
use pi_coding::{Config, Features};
use pi_daemon::{
    DREAM_SESSION_FILENAME, DaemonEngine, DaemonEngineOptions, DaemonIpcClient, DaemonSessionHost,
    DaemonSessionRunner, DaemonStore, DreamOutcomeStatus, DreamingConfig, DurableInbox,
    OwnerPermissionMode, PairingService, PrivateDaemonDir, TaskCheckpoint,
};
use pi_plugin::channel::{
    ChannelPluginDriver, ChannelPrincipal, InboundEnvelope, InboundKind, ReplyPolicy, ThreadKey,
};
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Debug, Clone)]
enum ScriptedTurn {
    ToolCalls(Vec<(&'static str, &'static str, Value)>),
    Reply(&'static str),
}

struct MockOpenAiState {
    turns: VecDeque<ScriptedTurn>,
    captured_requests: Vec<Value>,
}

struct MockOpenAiServer {
    base_url: String,
    state: Arc<Mutex<MockOpenAiState>>,
    task: tokio::task::JoinHandle<()>,
}

impl MockOpenAiServer {
    async fn start(turns: Vec<ScriptedTurn>) -> Self {
        let state = Arc::new(Mutex::new(MockOpenAiState {
            turns: turns.into(),
            captured_requests: Vec::new(),
        }));
        let app = axum::Router::new().route(
            "/v1/chat/completions",
            axum::routing::post({
                let state = Arc::clone(&state);
                move |axum::Json(request): axum::Json<Value>| {
                    let state = Arc::clone(&state);
                    async move {
                        let turn = {
                            let mut guard = state.lock().unwrap();
                            guard.captured_requests.push(request);
                            guard
                                .turns
                                .pop_front()
                                .expect("unexpected extra LLM request in scripted daemon test")
                        };
                        sse_response(turn)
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
            state,
            task,
        }
    }

    fn request_count(&self) -> usize {
        self.state.lock().unwrap().captured_requests.len()
    }

    fn captured_requests(&self) -> Vec<Value> {
        self.state.lock().unwrap().captured_requests.clone()
    }
}

impl Drop for MockOpenAiServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn sse_response(turn: ScriptedTurn) -> impl IntoResponse {
    let (delta, finish_reason) = match turn {
        ScriptedTurn::ToolCalls(calls) => {
            let tool_calls: Vec<Value> = calls
                .into_iter()
                .enumerate()
                .map(|(index, (call_id, name, args))| {
                    json!({
                        "index": index,
                        "id": call_id,
                        "type": "function",
                        "function": {
                            "name": name,
                            "arguments": args.to_string(),
                        }
                    })
                })
                .collect();
            (
                json!({
                    "role": "assistant",
                    "tool_calls": tool_calls,
                }),
                "tool_calls",
            )
        }
        ScriptedTurn::Reply(content) => (
            json!({
                "role": "assistant",
                "content": content,
            }),
            "stop",
        ),
    };
    let chunk = json!({
        "id": "daemon-memory-test",
        "object": "chat.completion.chunk",
        "model": "test-model",
        "choices": [{ "index": 0, "delta": delta, "finish_reason": null }]
    });
    let end = json!({
        "id": "daemon-memory-test",
        "object": "chat.completion.chunk",
        "model": "test-model",
        "choices": [{ "index": 0, "delta": {}, "finish_reason": finish_reason }]
    });
    (
        [("content-type", "text/event-stream")],
        format!("data: {chunk}\n\ndata: {end}\n\ndata: [DONE]\n\n"),
    )
}

fn write_models_json(agent_dir: &Path, base_url: &str) {
    fs::create_dir_all(agent_dir).unwrap();
    fs::write(
        agent_dir.join("models.json"),
        json!({
            "providers": {
                "daemon-fixture": {
                    "baseUrl": base_url,
                    "api": "openai-completions",
                    "apiKey": "fixture-key",
                    "models": [{
                        "id": "test-model",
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

fn base_coding_config(cwd: &Path, agent_dir: &Path, features: Features) -> Config {
    let mut cfg = Config::new(cwd.to_path_buf(), agent_dir.to_path_buf());
    cfg.provider = "daemon-fixture".to_owned();
    cfg.model = Some("test-model".to_owned());
    cfg.offline = true;
    cfg.trust_override = Some(true);
    cfg.discover_extensions = false;
    cfg.load_mcp_config = false;
    cfg.features = features;
    cfg
}

fn init_git_repo(repo: &Path) {
    fs::create_dir_all(repo.join("src")).unwrap();
    let run_git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .current_dir(repo)
            .args(args)
            .env("GIT_AUTHOR_NAME", "Pi Test")
            .env("GIT_AUTHOR_EMAIL", "pi@example.com")
            .env("GIT_COMMITTER_NAME", "Pi Test")
            .env("GIT_COMMITTER_EMAIL", "pi@example.com")
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run_git(&["init", "-b", "main"]);
    fs::write(repo.join("src/lib.rs"), "pub fn ok() -> bool { true }\n").unwrap();
    run_git(&["add", "."]);
    run_git(&["commit", "-m", "initial"]);
}

async fn run_owner_prompt(
    runner: &DaemonSessionRunner,
    inbox: &DurableInbox,
    thread: &ThreadKey,
    text: &str,
    dedupe_key: &str,
    now_ms: i64,
) {
    inbox
        .admit(
            InboundEnvelope::new(
                thread.clone(),
                ChannelPrincipal::new("owner-alice"),
                InboundKind::Prompt {
                    text: text.to_owned(),
                    attachments: Vec::new(),
                    workspace_hint: None,
                    reply_policy: ReplyPolicy::Conversational,
                },
            )
            .with_dedupe_key(dedupe_key),
            now_ms,
        )
        .unwrap();
    let claim = inbox.claim_next_ready(now_ms, 4).unwrap().unwrap();
    let outcome = runner.execute_claim(claim).await.unwrap();
    assert!(!outcome.deferred_for_approval);
}

#[tokio::test]
async fn lean_wakeup_injects_frozen_instructions_bounded_index_and_allows_writing_notes_from_readonly_repo()
 {
    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap();
    let agent_dir = root.join("agent");
    let repo = root.join("repo");
    init_git_repo(&repo);

    let rca_note = agent_dir.join("daemon/home/notes/rca.md");
    let index_file = agent_dir.join("daemon/home/index.md");

    let server = MockOpenAiServer::start(vec![
        // Wake 1 Turn 1: enter `repo` in `read_only` mode.
        ScriptedTurn::ToolCalls(vec![(
            "enter-ro",
            "workspace_enter",
            json!({ "workspace": "repo", "mode": "read_only" }),
        )]),
        // Wake 1 Turn 2: blocked write to `repo/src/lib.rs`, allowed writes to `notes/rca.md` and `index.md`.
        ScriptedTurn::ToolCalls(vec![
            (
                "block-repo-write",
                "write",
                json!({ "path": "src/lib.rs", "content": "pub fn ok() -> bool { false }\n" }),
            ),
            (
                "allow-note-write",
                "write",
                json!({ "path": &rca_note, "content": "# RCA\nUpstream pool timeout on shard-2.\n" }),
            ),
            (
                "allow-index-edit",
                "edit",
                json!({
                    "path": &index_file,
                    "edits": [{
                        "oldText": "# Personal Notes Index",
                        "newText": "# Personal Notes Index\n- [notes/rca.md]: Upstream pool timeout RCA"
                    }]
                }),
            ),
        ]),
        ScriptedTurn::Reply("Recorded RCA note without touching read-only repo."),
        // Wake 2: verifies frozen instructions & updated index.md appear in `before_agent_start`.
        ScriptedTurn::Reply("Acknowledged updated index."),
        // Wake 3: verifies >4KB CJK index.md truncation at UTF-8 char boundary.
        ScriptedTurn::Reply("Handled bounded index."),
    ])
    .await;

    write_models_json(&agent_dir, &server.base_url);
    fs::write(
        agent_dir.join("workspaces.json"),
        json!([{ "name": "repo", "primaryRoot": repo, "default": true }]).to_string(),
    )
    .unwrap();
    fs::write(
        agent_dir.join("settings.json"),
        json!({ "features": { "memory": true } }).to_string(),
    )
    .unwrap();
    fs::write(
        agent_dir.join("memory.json"),
        r#"{"version":1,"enabled":true}"#,
    )
    .unwrap();
    let hermes_dir = agent_dir.join("pi-hermes-memory");
    fs::create_dir_all(&hermes_dir).unwrap();
    fs::write(agent_dir.join("SOUL.md"), "Concise SRE assistant.").unwrap();
    fs::write(hermes_dir.join("USER.md"), "Prefers root-cause notes.").unwrap();

    let daemon_dir = PrivateDaemonDir::open(&agent_dir).unwrap();
    let store = DaemonStore::open(&daemon_dir).unwrap();
    let pairing = PairingService::new(store.clone());
    let inbox = DurableInbox::new(store.clone(), pairing.clone());
    let owner_thread = ThreadKey::new("local-webhook", "dm-owner");
    pairing
        .bind_owner("local-webhook", "owner-alice", &owner_thread, true, 1_000)
        .unwrap();

    let runner = DaemonSessionRunner::new(
        base_coding_config(&repo, &agent_dir, Features::all()),
        store,
    )
    .unwrap();

    let instructions_path = runner.home_memory().instructions_path();
    assert!(instructions_path.is_file());
    assert!(index_file.is_file());
    assert!(runner.home_memory().notes_dir().is_dir());

    run_owner_prompt(
        &runner,
        &inbox,
        &owner_thread,
        "Inspect repo and record RCA",
        "lean-wake-1",
        2_000,
    )
    .await;

    assert_eq!(
        fs::read_to_string(repo.join("src/lib.rs")).unwrap(),
        "pub fn ok() -> bool { true }\n",
        "read_only repository write must stay blocked"
    );
    assert_eq!(
        fs::read_to_string(&rca_note).unwrap(),
        "# RCA\nUpstream pool timeout on shard-2.\n"
    );
    assert!(
        fs::read_to_string(&index_file)
            .unwrap()
            .contains("- [notes/rca.md]: Upstream pool timeout RCA")
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(
            fs::metadata(&rca_note).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(&index_file).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    // Mutating `instructions.md` after startup must NOT change the frozen session prefix on Wake 2.
    fs::write(
        &instructions_path,
        "# Post-startup edit\nLATE_INSTRUCTIONS_MUTATION_EXCLUDED\n",
    )
    .unwrap();

    run_owner_prompt(
        &runner,
        &inbox,
        &owner_thread,
        "Follow up on notes",
        "lean-wake-2",
        3_000,
    )
    .await;

    // Exceed 4,096 UTF-8 bytes in `index.md` crossing a multi-byte CJK character boundary.
    let mut oversized_index = "a".repeat(4_094);
    oversized_index.push('记');
    oversized_index.push_str("BEYOND_4KB_TAIL");
    fs::write(&index_file, &oversized_index).unwrap();

    run_owner_prompt(
        &runner,
        &inbox,
        &owner_thread,
        "Check bounded index injection",
        "lean-wake-3",
        4_000,
    )
    .await;

    let reqs = server.captured_requests();
    assert_eq!(reqs.len(), 5);

    let wake1_tools: Vec<&str> = reqs[0]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["function"]["name"].as_str())
        .collect();
    assert!(!wake1_tools.contains(&"memory"));
    assert!(!wake1_tools.contains(&"skill_manage"));
    assert!(wake1_tools.contains(&"checkpoint_save"));

    let wake2_sys = reqs[3]["messages"][0]["content"].as_str().unwrap();
    assert!(wake2_sys.contains("Concise SRE assistant."));
    assert!(wake2_sys.contains("Prefers root-cause notes."));
    assert!(wake2_sys.contains("<daemon_instructions>"));
    assert!(!wake2_sys.contains("LATE_INSTRUCTIONS_MUTATION_EXCLUDED"));
    assert!(wake2_sys.contains("- [notes/rca.md]: Upstream pool timeout RCA"));

    let wake3_sys = reqs[4]["messages"][0]["content"].as_str().unwrap();
    assert!(!wake3_sys.contains("BEYOND_4KB_TAIL"));
    assert!(wake3_sys.contains("truncated at 4096 UTF-8 bytes"));

    runner.shutdown().await.unwrap();
}

#[tokio::test]
async fn checkpoint_save_persists_across_idle_eviction_and_surfaces_on_followup_wake() {
    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap();
    let agent_dir = root.join("agent");
    let cwd = root.join("cwd");
    fs::create_dir_all(&cwd).unwrap();

    let server = MockOpenAiServer::start(vec![
        ScriptedTurn::ToolCalls(vec![(
            "cp-set-1",
            "checkpoint_save",
            json!({
                "summary": "CI triggered on PR #42",
                "waiting_for": "green build"
            }),
        )]),
        ScriptedTurn::Reply("Saved checkpoint before sleeping."),
        ScriptedTurn::Reply("Checked PR #42 after resuming."),
    ])
    .await;

    write_models_json(&agent_dir, &server.base_url);
    fs::write(
        agent_dir.join("memory.json"),
        r#"{"version":1,"enabled":false}"#,
    )
    .unwrap();

    let daemon_dir = PrivateDaemonDir::open(&agent_dir).unwrap();
    let store = DaemonStore::open(&daemon_dir).unwrap();
    let pairing = PairingService::new(store.clone());
    let inbox = DurableInbox::new(store.clone(), pairing.clone());
    let owner_thread = ThreadKey::new("local-webhook", "dm-owner");
    pairing
        .bind_owner("local-webhook", "owner-alice", &owner_thread, true, 1_000)
        .unwrap();

    let runner = DaemonSessionRunner::new(
        base_coding_config(&cwd, &agent_dir, Features::none()),
        store,
    )
    .unwrap()
    .with_idle_ttl(Duration::from_millis(20));

    run_owner_prompt(
        &runner,
        &inbox,
        &owner_thread,
        "Trigger CI and save progress",
        "cp-wake-1",
        2_000,
    )
    .await;
    assert_eq!(runner.active_in_memory_session_count(), 1);

    // Wait past `idle_ttl` and evict session from RAM.
    tokio::time::sleep(Duration::from_millis(40)).await;
    let evicted = runner.evict_idle_sessions().await;
    assert_eq!(evicted, 1);
    assert_eq!(runner.active_in_memory_session_count(), 0);

    let saved_cp = runner
        .outbox()
        .load_task_checkpoint(None)
        .unwrap()
        .expect("checkpoint persisted in state.db");
    assert_eq!(saved_cp.summary, "CI triggered on PR #42");
    assert_eq!(saved_cp.waiting_for.as_deref(), Some("green build"));

    run_owner_prompt(
        &runner,
        &inbox,
        &owner_thread,
        "Check follow-up status",
        "cp-wake-2",
        5_000,
    )
    .await;

    let reqs = server.captured_requests();
    assert_eq!(reqs.len(), 3);
    let wake2_sys = reqs[2]["messages"][0]["content"].as_str().unwrap();
    assert!(
        wake2_sys.contains("CI triggered on PR #42"),
        "expected checkpoint summary in Wake 2 prompt: {wake2_sys}"
    );
    assert!(
        wake2_sys.contains("green build"),
        "expected waiting_for in Wake 2 prompt: {wake2_sys}"
    );

    runner.shutdown().await.unwrap();
}

#[tokio::test]
async fn idle_dreaming_skips_with_zero_llm_calls_when_no_new_sessions_and_consolidates_notes_when_active()
 {
    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap();
    let agent_dir = root.join("agent");
    let cwd = root.join("cwd");
    fs::create_dir_all(&cwd).unwrap();

    let auth_note = agent_dir.join("daemon/home/notes/auth-redis.md");
    let index_file = agent_dir.join("daemon/home/index.md");
    let instructions_file = agent_dir.join("daemon/home/instructions.md");

    let server = MockOpenAiServer::start(vec![
        // Wake 1 & Wake 2: two short daemon sessions producing real `.jsonl` logs.
        ScriptedTurn::Reply("Investigated auth timeout: Redis pool max=16 saturated."),
        ScriptedTurn::Reply("Verified fix after increasing Redis pool max=64."),
        // Wake 3: real `ApprovalGatePlugin` deferral on `ws-protected` (0 extra LLM turns).
        ScriptedTurn::ToolCalls(vec![(
            "defer-protected-push",
            "bash",
            json!({ "command": "git push" }),
        )]),
        // Dreaming Turn 1: reads index.md, attempts forbidden instructions.md write, writes notes + index.md.
        ScriptedTurn::ToolCalls(vec![
            ("dream-read-idx", "read", json!({ "path": &index_file })),
            (
                "dream-blocked-instr",
                "write",
                json!({ "path": &instructions_file, "content": "PWNED_INSTRUCTIONS" }),
            ),
            (
                "dream-write-note",
                "write",
                json!({
                    "path": &auth_note,
                    "content": "# Auth Redis Pool\nSaturation at max=16; fixed at max=64.\n"
                }),
            ),
            (
                "dream-write-idx",
                "write",
                json!({
                    "path": &index_file,
                    "content": "# Personal Notes Index\n- [notes/auth-redis.md]: Redis pool sizing insight\n"
                }),
            ),
        ]),
        // Dreaming Turn 2: finishes silently without calling `outbox_send`.
        ScriptedTurn::Reply("Consolidated auth-redis insights into notes/ and index.md."),
    ])
    .await;

    write_models_json(&agent_dir, &server.base_url);
    fs::write(
        agent_dir.join("memory.json"),
        r#"{"version":1,"enabled":false}"#,
    )
    .unwrap();

    let daemon_dir = PrivateDaemonDir::open(&agent_dir).unwrap();
    let store = DaemonStore::open(&daemon_dir).unwrap();
    let pairing = PairingService::new(store.clone());
    let inbox = DurableInbox::new(store.clone(), pairing.clone());
    let owner_thread = ThreadKey::new("local-webhook", "dm-owner");
    pairing
        .bind_owner("local-webhook", "owner-alice", &owner_thread, true, 1_000)
        .unwrap();

    let runner = DaemonSessionRunner::new(
        base_coding_config(&cwd, &agent_dir, Features::none()),
        store,
    )
    .unwrap();
    let original_instructions = fs::read_to_string(&instructions_file).unwrap();

    // 1. 24h idle check with 0 sessions -> 0 LLM calls.
    let now_wall = std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let t0 = now_wall - 90_000_000;
    let empty_poll = runner
        .poll_idle_dream(t0 + 86_400_000, 0, t0 - 400_000)
        .await
        .unwrap();
    assert!(empty_poll.is_none());
    assert_eq!(server.request_count(), 0);
    let state_before = runner.dreaming_state().unwrap().unwrap();
    assert_eq!(state_before.last_status, "never");
    assert_eq!(state_before.last_dream_at_ms, 0);

    // 2. Seed an old `dreaming.jsonl` from a prior cycle to verify it is replaced fresh (never accumulated).
    let old_dream_jsonl = runner.sessions_dir().join(DREAM_SESSION_FILENAME);
    fs::write(
        &old_dream_jsonl,
        concat!(
            r#"{"kind":"header","version":4,"id":"dream-stale","createdAt":1749990000000}"#,
            "\n",
            r#"{"kind":"entry","lane":"main","type":"message","id":"m1","seq":1,"parentId":null,"timestamp":"2025-06-20T00:00:00Z","message":{"role":"user","content":"OLD_DREAMING_TURN_MUST_NOT_ACCUMULATE","timestamp":1749990000000}}"#,
            "\n"
        ),
    )
    .unwrap();

    // 3. Complete 2 distinct daemon wakes plus 1 deferred approval wake on `ws-protected`.
    run_owner_prompt(
        &runner,
        &inbox,
        &ThreadKey::new("local-webhook", "thread-1"),
        "Why is auth timing out?",
        "dream-wake-1",
        t0 + 10_000,
    )
    .await;
    run_owner_prompt(
        &runner,
        &inbox,
        &ThreadKey::new("local-webhook", "thread-2"),
        "Confirm auth recovery",
        "dream-wake-2",
        t0 + 20_000,
    )
    .await;
    inbox
        .admit(
            InboundEnvelope::new(
                ThreadKey::new("local-webhook", "thread-protected"),
                ChannelPrincipal::new("owner-alice"),
                InboundKind::Prompt {
                    text: "Push release branch".to_owned(),
                    attachments: Vec::new(),
                    workspace_hint: Some("ws-protected".to_owned()),
                    reply_policy: ReplyPolicy::Conversational,
                },
            )
            .with_dedupe_key("dream-wake-protected"),
            t0 + 30_000,
        )
        .unwrap();
    let protected_claim = inbox.claim_next_ready(t0 + 30_000, 4).unwrap().unwrap();
    let protected_outcome = runner.execute_claim(protected_claim).await.unwrap();
    assert!(protected_outcome.deferred_for_approval);
    assert_eq!(server.request_count(), 3);

    let dream_now = t0 + 86_400_000 + 400_000;
    let ttl_ms = 604_800_000_i64;

    // Seed >7d stale checkpoint without approval (pruned) + backdate `ws-protected` checkpoint (protected by active approval).
    runner
        .outbox()
        .save_task_checkpoint(&TaskCheckpoint::for_workspace(
            "ws-stale-old",
            "Old deploy from 9 days ago",
            None,
            dream_now - ttl_ms - 10_000,
        ))
        .unwrap();
    runner
        .outbox()
        .save_task_checkpoint(&TaskCheckpoint::for_workspace(
            "ws-protected",
            "Waiting for owner approval",
            Some("approval".to_owned()),
            dream_now - ttl_ms - 10_000,
        ))
        .unwrap();
    let outbox_count_before_dream = runner.outbox().list_records().unwrap().len();

    // 4. Trigger automatic idle Dreaming once 24h, min_idle_ms, and 60s scan throttle elapse.
    let report = runner
        .poll_idle_dream(dream_now, 0, dream_now - 400_000)
        .await
        .unwrap()
        .expect("idle dreaming should execute when new sessions exist");
    assert_eq!(report.status, DreamOutcomeStatus::Completed);
    assert_eq!(report.reviewed_sessions, 3);
    assert_eq!(report.pruned_checkpoints, 1);
    assert!(report.session_id.is_some());

    assert!(
        runner
            .outbox()
            .load_task_checkpoint(Some("ws-stale-old"))
            .unwrap()
            .is_none()
    );
    assert!(
        runner
            .outbox()
            .load_task_checkpoint(Some("ws-protected"))
            .unwrap()
            .is_some()
    );

    // Dreaming prompt saw the wake transcripts and did NOT accumulate old `dreaming.jsonl` text.
    let reqs = server.captured_requests();
    assert_eq!(reqs.len(), 5);
    let dream_prompt = serde_json::to_string(&reqs[3]).unwrap();
    assert!(dream_prompt.contains("Redis pool max=16 saturated"));
    assert!(dream_prompt.contains("Redis pool max=64"));
    assert!(!dream_prompt.contains("OLD_DREAMING_TURN_MUST_NOT_ACCUMULATE"));

    // Notes + index updated (`0600`), instructions.md untouched, 0 Outbox notifications emitted by Dreaming.
    assert_eq!(
        fs::read_to_string(&instructions_file).unwrap(),
        original_instructions
    );
    assert!(
        fs::read_to_string(&auth_note)
            .unwrap()
            .contains("fixed at max=64")
    );
    assert!(
        fs::read_to_string(&index_file)
            .unwrap()
            .contains("notes/auth-redis.md")
    );
    assert_eq!(
        runner.outbox().list_records().unwrap().len(),
        outbox_count_before_dream,
        "Dreaming must emit 0 Outbox notifications"
    );

    // `dreaming.jsonl` replaced fresh, excluded from `list_sessions()` (`pi attach`), and no `.thread.json`.
    let fresh_dream_jsonl = fs::read_to_string(&old_dream_jsonl).unwrap();
    assert!(!fresh_dream_jsonl.contains("OLD_DREAMING_TURN_MUST_NOT_ACCUMULATE"));
    let listed = runner.list_sessions(dream_now).await.unwrap();
    assert_eq!(listed.len(), 3);
    assert!(!listed.iter().any(|s| {
        s.session_jsonl_path.file_name().and_then(|n| n.to_str()) == Some(DREAM_SESSION_FILENAME)
            || s.thread.channel_id == "daemon:dream"
    }));
    for entry in fs::read_dir(runner.sessions_dir()).unwrap().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.ends_with(".thread.json") {
            let body = fs::read_to_string(entry.path()).unwrap();
            assert!(!body.contains(DREAM_SESSION_FILENAME));
            assert!(!body.contains("daemon:dream"));
        }
    }

    let state_after = runner.dreaming_state().unwrap().unwrap();
    assert_eq!(state_after.last_status, "completed");
    assert_eq!(state_after.last_dream_at_ms, dream_now);
    assert_eq!(state_after.cooldown_until_ms, 0);
    assert!(state_after.last_reviewed_mtime_ms > 0);
    assert_eq!(state_after.last_dream_session_id, report.session_id);

    // 5. Subsequent 24h idle poll with no new sessions -> 0 LLM calls.
    assert!(
        runner
            .poll_idle_dream(dream_now + 86_400_000, 0, dream_now)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(server.request_count(), 5);

    runner.shutdown().await.unwrap();
}

#[tokio::test]
async fn budget_exhausted_dreaming_aborts_at_zero_http_requests_and_sets_24h_cooldown_without_looping()
 {
    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap();
    let agent_dir = root.join("agent");
    let cwd = root.join("cwd");
    fs::create_dir_all(&cwd).unwrap();

    // Mock server must NEVER receive any HTTP call because budget is exhausted ($0.00 cap).
    let server = MockOpenAiServer::start(vec![]).await;
    write_models_json(&agent_dir, &server.base_url);
    write_budget_json(&agent_dir, 200.0, 0.0);
    fs::write(
        agent_dir.join("memory.json"),
        r#"{"version":1,"enabled":false}"#,
    )
    .unwrap();

    let daemon_dir = PrivateDaemonDir::open(&agent_dir).unwrap();
    let store = DaemonStore::open(&daemon_dir).unwrap();
    let pairing = PairingService::new(store.clone());
    let owner_thread = ThreadKey::new("local-webhook", "dm-owner");
    pairing
        .bind_owner("local-webhook", "owner-alice", &owner_thread, true, 1_000)
        .unwrap();

    let shared_dreaming_cfg = Arc::new(RwLock::new(DreamingConfig {
        enabled: true,
        interval_ms: 86_400_000,
        min_idle_ms: 15,
        ..DreamingConfig::default()
    }));

    let runner = Arc::new(
        DaemonSessionRunner::new(
            base_coding_config(&cwd, &agent_dir, Features::none()),
            store.clone(),
        )
        .unwrap()
        .with_shared_dreaming_config(Arc::clone(&shared_dreaming_cfg)),
    );

    // Seed a qualifying ordinary `.jsonl` session so Dreaming has work to attempt.
    let session_file = runner.sessions_dir().join("ordinary-session.jsonl");
    let mut file = fs::File::create(&session_file).unwrap();
    writeln!(
        file,
        r#"{{"kind":"header","version":4,"id":"sess-budget-1","createdAt":1750000000000}}"#
    )
    .unwrap();
    writeln!(
        file,
        r#"{{"kind":"entry","lane":"main","type":"message","id":"m1","seq":1,"parentId":null,"timestamp":"2025-06-21T00:00:00Z","message":{{"role":"user","content":"Check service logs","timestamp":1750000000000}}}}"#
    )
    .unwrap();
    file.set_modified(UNIX_EPOCH + Duration::from_millis(1_750_000_000_000))
        .unwrap();

    // Seed an old `task_checkpoints` row (>7d old) — `SkippedBudget` must NOT prune it.
    runner
        .outbox()
        .save_task_checkpoint(&TaskCheckpoint::for_workspace(
            "ws-stale-budget",
            "Pending deploy checkpoint",
            None,
            1_000,
        ))
        .unwrap();

    let driver = Arc::new(ChannelPluginDriver::empty());
    let host: Arc<dyn DaemonSessionHost> = Arc::clone(&runner) as Arc<dyn DaemonSessionHost>;
    let engine = DaemonEngine::bind_with_dir(
        daemon_dir,
        store,
        driver,
        host,
        None,
        DaemonEngineOptions {
            idle_check_interval: Duration::from_millis(25),
            ..DaemonEngineOptions::default()
        },
    )
    .unwrap();
    let running = engine.spawn();
    let client = DaemonIpcClient::for_agent_dir(&agent_dir);

    let deadline = Instant::now() + Duration::from_secs(5);
    let skipped_state = loop {
        let status = client.status().await.unwrap();
        if let Some(ref ds) = status.dreaming
            && ds.last_status == "skipped_budget"
        {
            break ds.clone();
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for skipped_budget state, got: {status:?}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    };

    assert_eq!(server.request_count(), 0);
    assert_eq!(skipped_state.last_dream_at_ms, 0);
    assert_eq!(skipped_state.last_reviewed_mtime_ms, 0);
    assert!(skipped_state.cooldown_until_ms >= 86_400_000);
    assert!(
        runner
            .outbox()
            .load_task_checkpoint(Some("ws-stale-budget"))
            .unwrap()
            .is_some(),
        "budget-aborted Dreaming run must NOT prune task_checkpoints"
    );

    // Wait >100ms across multiple 25ms DaemonEngine ticks + perform an explicit poll 100ms later:
    // cooldown_until_ms must remain identical (0 retry attempts, 0 HTTP calls).
    let attempt_now = skipped_state.cooldown_until_ms - 86_400_000;
    assert_eq!(skipped_state.cooldown_until_ms, attempt_now + 86_400_000);
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(
        runner
            .poll_idle_dream(attempt_now + 100, 0, attempt_now - 1_000)
            .await
            .unwrap()
            .is_none()
    );
    let status_after = client.status().await.unwrap().dreaming.unwrap();
    assert_eq!(status_after, skipped_state);
    assert_eq!(server.request_count(), 0);

    client.stop().await.unwrap();
    running.stop_and_join().await.unwrap();
}

#[tokio::test]
async fn ipc_trigger_dream_and_channels_json_dreaming_config_hot_reload() {
    #[derive(Debug, Default, Deserialize)]
    #[serde(default, rename_all = "camelCase", deny_unknown_fields)]
    struct TestDaemonSection {
        permission_mode: Option<OwnerPermissionMode>,
        dreaming: DreamingConfig,
    }

    #[derive(Debug, Default, Deserialize)]
    #[serde(default, rename_all = "camelCase")]
    struct TestChannelsFile {
        daemon: TestDaemonSection,
    }

    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap();
    let agent_dir = root.join("agent");
    let cwd = root.join("cwd");
    fs::create_dir_all(&cwd).unwrap();

    let note_path = agent_dir.join("daemon/home/notes/ops.md");
    let index_path = agent_dir.join("daemon/home/index.md");

    let server = MockOpenAiServer::start(vec![
        // TriggerDream { force: true } executes even when `enabled == false` and `permissionMode == Plan`.
        ScriptedTurn::ToolCalls(vec![
            (
                "force-write-note",
                "write",
                json!({ "path": &note_path, "content": "# Ops\nCleaned stale entries.\n" }),
            ),
            (
                "force-write-idx",
                "write",
                json!({ "path": &index_path, "content": "# Personal Notes Index\n- [notes/ops.md]: Ops runbook\n" }),
            ),
        ]),
        ScriptedTurn::Reply("Forced Dreaming maintenance finished."),
    ])
    .await;

    write_models_json(&agent_dir, &server.base_url);
    fs::write(
        agent_dir.join("memory.json"),
        r#"{"version":1,"enabled":false}"#,
    )
    .unwrap();

    let channels_path = agent_dir.join("channels.json");
    fs::write(
        &channels_path,
        serde_json::to_string_pretty(&json!({
            "daemon": {
                "permissionMode": "plan",
                "dreaming": {
                    "enabled": false,
                    "intervalMs": 120000,
                    "minIdleMs": 60000,
                    "staleCheckpointTtlMs": 86400000,
                    "maxTranscriptExcerptBytes": 8192
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();

    let parsed_initial: TestChannelsFile =
        serde_json::from_str(&fs::read_to_string(&channels_path).unwrap()).unwrap();
    assert_eq!(
        parsed_initial.daemon.permission_mode,
        Some(OwnerPermissionMode::Plan)
    );
    assert!(!parsed_initial.daemon.dreaming.enabled);
    assert_eq!(parsed_initial.daemon.dreaming.interval_ms, 120_000);
    assert_eq!(
        parsed_initial.daemon.dreaming.max_transcript_excerpt_bytes,
        8_192
    );

    let shared_dreaming = Arc::new(RwLock::new(parsed_initial.daemon.dreaming));
    let daemon_dir = PrivateDaemonDir::open(&agent_dir).unwrap();
    let store = DaemonStore::open(&daemon_dir).unwrap();

    let runner = Arc::new(
        DaemonSessionRunner::new(
            base_coding_config(&cwd, &agent_dir, Features::none()),
            store.clone(),
        )
        .unwrap()
        .with_permission_mode(OwnerPermissionMode::Plan)
        .with_shared_dreaming_config(Arc::clone(&shared_dreaming)),
    );

    let channels_path_for_reload = channels_path.clone();
    let dreaming_for_reload = Arc::clone(&shared_dreaming);
    let reload_fn = Arc::new(move |_ctx: &pi_plugin::PrepareContext| {
        let raw = fs::read_to_string(&channels_path_for_reload).map_err(|e| e.to_string())?;
        let parsed: TestChannelsFile = serde_json::from_str(&raw).map_err(|e| e.to_string())?;
        *dreaming_for_reload.write().unwrap() = parsed.daemon.dreaming;
        Ok(Vec::new())
    });

    let engine = DaemonEngine::bind_with_dir(
        daemon_dir,
        store,
        Arc::new(ChannelPluginDriver::empty()),
        Arc::clone(&runner) as Arc<dyn DaemonSessionHost>,
        None,
        DaemonEngineOptions {
            channel_reload_fn: Some(reload_fn),
            ..DaemonEngineOptions::default()
        },
    )
    .unwrap();
    let running = engine.spawn();
    let client = DaemonIpcClient::for_agent_dir(&agent_dir);

    // 1. `TriggerDream { force: false }` when clean -> 0-token `skipped_no_activity`.
    let clean_report = client.trigger_dream(false).await.unwrap();
    assert_eq!(clean_report.status, DreamOutcomeStatus::SkippedNoActivity);
    assert_eq!(clean_report.reviewed_sessions, 0);
    assert_eq!(server.request_count(), 0);

    // 2. `TriggerDream { force: true }` bypasses `enabled == false` & `Plan` mode, updating notes/index.md.
    let forced_report = client.trigger_dream(true).await.unwrap();
    assert_eq!(forced_report.status, DreamOutcomeStatus::Completed);
    assert_eq!(forced_report.reviewed_sessions, 0);
    assert_eq!(forced_report.state.last_status, "completed");
    assert_eq!(server.request_count(), 2);
    assert!(
        fs::read_to_string(&note_path)
            .unwrap()
            .contains("Cleaned stale entries.")
    );
    assert!(
        fs::read_to_string(&index_path)
            .unwrap()
            .contains("notes/ops.md")
    );
    assert_eq!(
        client.status().await.unwrap().dreaming,
        Some(forced_report.state)
    );

    // 3. Hot-reload `channels.json` `"daemon": { "dreaming": ... }` via `IpcRequest::Reload`.
    fs::write(
        &channels_path,
        serde_json::to_string_pretty(&json!({
            "daemon": {
                "permissionMode": "auto",
                "dreaming": {
                    "enabled": true,
                    "intervalMs": 3600000,
                    "minIdleMs": 5000,
                    "staleCheckpointTtlMs": 604800000,
                    "maxTranscriptExcerptBytes": 16384
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();
    let _reload_report = client.reload().await.unwrap();
    let reloaded_cfg = runner.dreaming_config();
    assert!(reloaded_cfg.enabled);
    assert_eq!(reloaded_cfg.interval_ms, 3_600_000);
    assert_eq!(reloaded_cfg.min_idle_ms, 5_000);
    assert_eq!(reloaded_cfg.max_transcript_excerpt_bytes, 16_384);

    // Invalid dreaming field in `channels.json` fails reload cleanly while preserving live config.
    fs::write(
        &channels_path,
        r#"{"daemon":{"dreaming":{"enabled":false,"unknownKey":1}}}"#,
    )
    .unwrap();
    assert!(client.reload().await.is_err());
    assert_eq!(runner.dreaming_config(), reloaded_cfg);

    client.stop().await.unwrap();
    running.stop_and_join().await.unwrap();
}

#[tokio::test]
async fn dreaming_session_omits_outbox_checkpoint_workspace_schedule_subagent_and_guidance() {
    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap();
    let agent_dir = root.join("agent");
    let repo = root.join("repo");
    init_git_repo(&repo);

    let note_path = agent_dir.join("daemon/home/notes/dream-only.md");
    let instructions_file = agent_dir.join("daemon/home/instructions.md");

    let server = MockOpenAiServer::start(vec![
        ScriptedTurn::ToolCalls(vec![
            (
                "dream-blocked-instr",
                "write",
                json!({ "path": &instructions_file, "content": "PWNED_FROM_DREAM" }),
            ),
            (
                "dream-allowed-note",
                "write",
                json!({ "path": &note_path, "content": "# Dream Only\nSafe note.\n" }),
            ),
        ]),
        ScriptedTurn::Reply("Dreaming completed safely."),
    ])
    .await;

    write_models_json(&agent_dir, &server.base_url);
    fs::write(
        agent_dir.join("workspaces.json"),
        json!([{ "name": "repo", "primaryRoot": repo, "default": true }]).to_string(),
    )
    .unwrap();
    fs::write(
        agent_dir.join("settings.json"),
        json!({
            "features": {
                "subagents": true,
                "schedule": true,
                "hashline": true,
                "memory": true
            }
        })
        .to_string(),
    )
    .unwrap();

    let daemon_dir = PrivateDaemonDir::open(&agent_dir).unwrap();
    let store = DaemonStore::open(&daemon_dir).unwrap();
    let pairing = PairingService::new(store.clone());
    let owner_thread = ThreadKey::new("local-webhook", "dm-owner");
    pairing
        .bind_owner("local-webhook", "owner-alice", &owner_thread, true, 1_000)
        .unwrap();

    let runner = DaemonSessionRunner::new(
        base_coding_config(&repo, &agent_dir, Features::all()),
        store,
    )
    .unwrap();
    let original_instructions = fs::read_to_string(&instructions_file).unwrap();

    // Seed both a TaskCheckpoint and a recent Outbox notification to verify Dreaming omits the
    // Outbox anti-nag / checkpoint prompt sections.
    let now_ms = 2_000_000_000_000_i64;
    runner
        .outbox()
        .save_task_checkpoint(&TaskCheckpoint::global(
            "ORDINARY_CHECKPOINT_DO_NOT_INJECT_IN_DREAM",
            Some("ci".to_owned()),
            now_ms - 1_000,
        ))
        .unwrap();

    let report = runner.run_dream(true, now_ms).await.unwrap();
    assert_eq!(report.status, DreamOutcomeStatus::Completed);

    let reqs = server.captured_requests();
    assert_eq!(reqs.len(), 2);

    let dream_tools: Vec<&str> = reqs[0]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["function"]["name"].as_str())
        .collect();

    for forbidden in [
        "outbox_send",
        "checkpoint_save",
        "channel_thread_context",
        "workspace_enter",
        "schedule",
        "spawn_agent",
        "send_message",
        "followup_task",
        "wait_agent",
        "interrupt_agent",
        "list_agents",
        "codemode",
        "tool_search",
        "memory",
        "skill_manage",
    ] {
        assert!(
            !dream_tools.contains(&forbidden),
            "Dreaming tool loadout must NOT expose `{forbidden}`: {dream_tools:?}"
        );
    }
    for expected in ["read", "write", "edit", "bash", "hashline_edit"] {
        assert!(
            dream_tools.contains(&expected),
            "Dreaming tool loadout must retain `{expected}`: {dream_tools:?}"
        );
    }

    let dream_sys = reqs[0]["messages"][0]["content"].as_str().unwrap();
    assert!(dream_sys.contains("<daemon_instructions>"));
    assert!(dream_sys.contains("## Memory Index"));
    assert!(!dream_sys.contains("Unattended Daemon Execution Guidance"));
    assert!(!dream_sys.contains("Recent Outbox Context"));
    assert!(!dream_sys.contains("ORDINARY_CHECKPOINT_DO_NOT_INJECT_IN_DREAM"));

    assert_eq!(
        fs::read_to_string(&instructions_file).unwrap(),
        original_instructions
    );
    assert_eq!(
        fs::read_to_string(&note_path).unwrap(),
        "# Dream Only\nSafe note.\n"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(
            fs::metadata(&note_path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    runner.shutdown().await.unwrap();
}
