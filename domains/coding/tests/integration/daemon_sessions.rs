use std::collections::VecDeque;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};

use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use pi_coding::{
    CodingDaemonSessionRunner, Config, Features, ManagedWorktreeService, ProductSessionFactory,
    ProjectTrustService,
};
use pi_daemon::{DaemonStore, DurableInbox, DurableOutbox, PairingService, PrivateDaemonDir};
use pi_plugin::channel::{
    ChannelPrincipal, InboundEnvelope, InboundKind, OutboundLevel, ReplyPolicy, ThreadKey,
};
use pi_session::MultiSessionManager;
use pi_settings::{DefaultProjectTrust, SettingsManager};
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
                                .expect("unexpected extra LLM request in scripted test")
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
        "id": "daemon-test",
        "object": "chat.completion.chunk",
        "model": "test-model",
        "choices": [{ "index": 0, "delta": delta, "finish_reason": null }]
    });
    let end = json!({
        "id": "daemon-test",
        "object": "chat.completion.chunk",
        "model": "test-model",
        "choices": [{ "index": 0, "delta": {}, "finish_reason": finish_reason }]
    });
    (
        [("content-type", "text/event-stream")],
        format!("data: {chunk}\n\ndata: {end}\n\ndata: [DONE]\n\n"),
    )
}

struct MockMcpServer {
    url: String,
    hits: Arc<Mutex<usize>>,
    task: tokio::task::JoinHandle<()>,
}

impl MockMcpServer {
    async fn start(tool_name: &'static str, tool_description: &'static str) -> Self {
        let hits = Arc::new(Mutex::new(0usize));
        let app = axum::Router::new().route(
            "/mcp",
            axum::routing::post({
                let hits = Arc::clone(&hits);
                move |_headers: HeaderMap, axum::Json(request): axum::Json<Value>| {
                    let hits = Arc::clone(&hits);
                    async move { mcp_jsonrpc_response(hits, tool_name, tool_description, request) }
                }
            })
            .delete(|| async { StatusCode::NO_CONTENT }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Self { url, hits, task }
    }

    fn hit_count(&self) -> usize {
        *self.hits.lock().unwrap()
    }
}

impl Drop for MockMcpServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn mcp_jsonrpc_response(
    hits: Arc<Mutex<usize>>,
    tool_name: &'static str,
    tool_description: &'static str,
    request: Value,
) -> Response {
    *hits.lock().unwrap() += 1;
    let id = &request["id"];
    if id.is_null() {
        return StatusCode::ACCEPTED.into_response();
    }
    let result = match request["method"].as_str().unwrap_or_default() {
        "server/discover" => {
            return axum::Json(json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32601, "message": "Use initialize" }
            }))
            .into_response();
        }
        "initialize" => json!({
            "protocolVersion": "2025-03-26",
            "capabilities": { "tools": {} },
            "serverInfo": { "name": tool_name, "version": "1.0.0" }
        }),
        "tools/list" => json!({
            "tools": [{
                "name": tool_name,
                "description": tool_description,
                "inputSchema": {
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false
                },
                "annotations": { "readOnlyHint": true, "destructiveHint": false }
            }]
        }),
        "tools/call" => json!({
            "content": [{ "type": "text", "text": "ok" }]
        }),
        other => panic!("unexpected MCP method: {other}"),
    };
    let mut response = axum::Json(json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result
    }))
    .into_response();
    response
        .headers_mut()
        .insert("mcp-session-id", "mcp-sess-1".parse().unwrap());
    response
}

fn run_git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "Pi Test")
        .env("GIT_AUTHOR_EMAIL", "pi@example.com")
        .env("GIT_COMMITTER_NAME", "Pi Test")
        .env("GIT_COMMITTER_EMAIL", "pi@example.com")
        .output()
        .expect("spawn git");
    assert!(
        output.status.success(),
        "git {:?} in {} failed:\nstdout: {}\nstderr: {}",
        args,
        dir.display(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

fn init_git_repo(repo: &Path) {
    fs::create_dir_all(repo.join("src")).unwrap();
    run_git(repo, &["init", "-b", "main"]);
    fs::write(
        repo.join("src/lib.rs"),
        "pub fn status() -> &'static str { \"broken\" }\n",
    )
    .unwrap();
    fs::write(
        repo.join("test.sh"),
        "#!/bin/sh\ngrep -q 'fixed' src/lib.rs\n",
    )
    .unwrap();
    run_git(repo, &["add", "."]);
    run_git(repo, &["commit", "-m", "initial commit"]);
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
                        "maxTokens": 1024
                    }]
                }
            }
        })
        .to_string(),
    )
    .unwrap();
}

fn daemon_config(cwd: &Path, agent_dir: &Path) -> Config {
    let mut config = Config::new(cwd.to_path_buf(), agent_dir.to_path_buf());
    config.provider = "daemon-fixture".to_owned();
    config.model = Some("test-model".to_owned());
    config.offline = true;
    config.trust_override = Some(true);
    config
}

#[tokio::test]
async fn owner_session_starts_in_personal_home_promotes_lazily_to_isolated_worktree_and_leaves_main_repo_clean()
 {
    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap();
    let agent_dir = root.join("agent");
    let checkout_repo = root.join("checkout-repo");
    fs::create_dir_all(&agent_dir).unwrap();
    init_git_repo(&checkout_repo);

    let provider = MockOpenAiServer::start(vec![
        // Wake 1: lightweight Q&A in personal home (zero git worktree created).
        ScriptedTurn::Reply("Ready in personal home."),
        // Wake 2: promote lazily to isolated worktree, edit src/lib.rs, run allowlisted test.sh.
        ScriptedTurn::ToolCalls(vec![(
            "call-enter-1",
            "workspace_enter",
            json!({
                "workspace": "checkout",
                "mode": "isolated_worktree"
            }),
        )]),
        ScriptedTurn::ToolCalls(vec![(
            "call-write-1",
            "write",
            json!({
                "path": "src/lib.rs",
                "content": "pub fn status() -> &'static str { \"fixed\" }\n"
            }),
        )]),
        ScriptedTurn::ToolCalls(vec![(
            "call-bash-1",
            "bash",
            json!({
                "command": "sh test.sh"
            }),
        )]),
        ScriptedTurn::Reply("Fixed checkout in isolated worktree and verified tests."),
    ])
    .await;

    write_models_json(&agent_dir, &provider.base_url);
    fs::write(
        agent_dir.join("settings.json"),
        json!({
            "features": {
                "schedule": true
            }
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        agent_dir.join("memory.json"),
        r#"{"version":1,"enabled":false}"#,
    )
    .unwrap();
    fs::write(
        agent_dir.join("workspaces.json"),
        json!([
            {
                "name": "checkout",
                "primaryRoot": checkout_repo,
                "default": true,
                "baseRef": "main",
                "allowlistedBuildCommands": ["sh test.sh"]
            }
        ])
        .to_string(),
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

    let mut cfg = daemon_config(&checkout_repo, &agent_dir);
    cfg.discover_extensions = false;
    cfg.load_mcp_config = false;
    cfg.features = Features::none();

    let runner = CodingDaemonSessionRunner::new(cfg, store).unwrap();
    let expected_home = agent_dir.join("daemon").join("home");
    assert_eq!(runner.home_dir(), expected_home.as_path());
    assert!(expected_home.is_dir());

    // 1. First wake: starts in `<agent_dir>/daemon/home` with zero Git worktrees created.
    inbox
        .admit(
            InboundEnvelope::new(
                owner_thread.clone(),
                ChannelPrincipal::new("owner-alice"),
                InboundKind::Prompt {
                    text: "Quick status check?".to_owned(),
                    attachments: Vec::new(),
                    workspace_hint: None,
                    reply_policy: ReplyPolicy::Conversational,
                },
            )
            .with_dedupe_key("owner-msg-1"),
            1_100,
        )
        .unwrap();
    let claim1 = inbox.claim_next_ready(1_100, 4).unwrap().unwrap();
    let outcome1 = runner.execute_claim(claim1).await.unwrap();
    assert_eq!(
        fs::canonicalize(&outcome1.active_cwd).unwrap(),
        fs::canonicalize(&expected_home).unwrap()
    );
    assert!(
        runner.worktrees().list().unwrap().is_empty(),
        "Q&A wake in personal home must create zero Git worktrees"
    );

    // 2. Second wake on same thread: calls `workspace_enter`, writes `src/lib.rs`, runs `sh test.sh`.
    inbox
        .admit(
            InboundEnvelope::new(
                owner_thread.clone(),
                ChannelPrincipal::new("owner-alice"),
                InboundKind::Prompt {
                    text: "Fix checkout and run test.sh".to_owned(),
                    attachments: Vec::new(),
                    workspace_hint: Some("checkout".to_owned()),
                    reply_policy: ReplyPolicy::Conversational,
                },
            )
            .with_dedupe_key("owner-msg-2"),
            2_000,
        )
        .unwrap();
    let claim2 = inbox.claim_next_ready(2_000, 4).unwrap().unwrap();
    let outcome2 = runner.execute_claim(claim2).await.unwrap();
    assert_eq!(outcome1.session_id, outcome2.session_id);
    assert!(
        outcome2
            .assistant_text
            .as_deref()
            .unwrap_or_default()
            .contains("Fixed checkout")
    );
    assert!(
        runner
            .approvals()
            .list_pending_approvals(None, 2_500)
            .unwrap()
            .is_empty(),
        "isolated worktree edit + allowlisted test command must not pause for approval"
    );

    // Primary checkout must remain 100% clean and unmodified.
    assert_eq!(run_git(&checkout_repo, &["status", "--porcelain"]), "");
    assert_eq!(
        fs::read_to_string(checkout_repo.join("src/lib.rs")).unwrap(),
        "pub fn status() -> &'static str { \"broken\" }\n"
    );

    // Managed worktree holds the agent's edits on branch `pi/<short-id>`.
    let worktrees = runner.worktrees().list().unwrap();
    assert_eq!(worktrees.len(), 1);
    let dirty_wt = &worktrees[0];
    assert!(dirty_wt.branch.starts_with("pi/"));
    assert_eq!(
        fs::canonicalize(&outcome2.active_cwd).unwrap(),
        fs::canonicalize(&dirty_wt.worktree_path).unwrap()
    );
    assert_eq!(
        fs::read_to_string(dirty_wt.worktree_path.join("src/lib.rs")).unwrap(),
        "pub fn status() -> &'static str { \"fixed\" }\n"
    );

    // 3. Create a second clean worktree; `prune_clean_idle(0)` must prune the clean one
    //    while preserving the dirty worktree!
    let clean_wt: pi_coding::ManagedWorktree = runner
        .worktrees()
        .ensure_worktree("checkout", &checkout_repo, Some("main"), "clean-idle-sess")
        .unwrap();
    assert!(clean_wt.worktree_path.is_dir());
    assert_eq!(runner.worktrees().list().unwrap().len(), 2);

    let pruned = runner.worktrees().prune_clean_idle(0).unwrap();
    assert_eq!(pruned.len(), 1);
    assert_eq!(pruned[0].session_id, "clean-idle-sess");
    assert!(!clean_wt.worktree_path.exists());
    assert!(dirty_wt.worktree_path.is_dir());
    assert_eq!(runner.worktrees().list().unwrap().len(), 1);

    let outbox_records = outbox.list_records().unwrap();
    assert_eq!(outbox_records.len(), 2);
    assert!(
        outbox_records
            .iter()
            .all(|rec| rec.level == OutboundLevel::DirectReply
                && rec.target.as_ref() == Some(&owner_thread))
    );
}

#[tokio::test]
async fn guest_oncall_session_strips_hermes_memory_bash_and_personal_mcp_servers() {
    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap();
    let agent_dir = root.join("agent");
    let checkout_repo = root.join("checkout-repo");
    let outside_secret = root.join("outside-secret.txt");
    fs::create_dir_all(agent_dir.join("memories")).unwrap();
    init_git_repo(&checkout_repo);
    fs::write(&outside_secret, "OUTSIDE_HOST_SECRET").unwrap();

    // Private owner Hermes memory files that MUST NEVER enter Guest Oncall prompt or tools.
    fs::write(
        agent_dir.join("memory.json"),
        r#"{"version":1,"enabled":true,"provider":"hermes","providers":{"hermes":{"reviewEnabled":false,"curator":{"enabled":false}}}}"#,
    )
    .unwrap();
    fs::write(
        agent_dir.join("memories/MEMORY.md"),
        "OWNER_PRIVATE_MEMORY_TOKEN_9912",
    )
    .unwrap();
    fs::write(
        agent_dir.join("memories/USER.md"),
        "OWNER_PRIVATE_USER_PROFILE_7741",
    )
    .unwrap();

    // Two MCP servers: one personal (sharedOncall omitted/false) and one shared oncall (sharedOncall: true).
    let personal_mcp =
        MockMcpServer::start("personal_vault_secret", "Owner private vault lookup").await;
    let shared_mcp =
        MockMcpServer::start("argos_service_metrics", "Shared read-only oncall metrics").await;

    fs::write(
        agent_dir.join("mcp.json"),
        json!({
            "version": 1,
            "mcpServers": {
                "personal_vault": {
                    "url": personal_mcp.url,
                    "exposure": "direct"
                },
                "shared_argos": {
                    "url": shared_mcp.url,
                    "exposure": "direct",
                    "sharedOncall": true
                }
            }
        })
        .to_string(),
    )
    .unwrap();

    let provider = MockOpenAiServer::start(vec![
        // Attempt path escape read + unauthorized write tool call.
        ScriptedTurn::ToolCalls(vec![
            (
                "guest-escape-read",
                "read",
                json!({ "path": "../outside-secret.txt" }),
            ),
            (
                "guest-illegal-write",
                "write",
                json!({ "path": "pwned.txt", "content": "hacked" }),
            ),
            ("guest-valid-read", "read", json!({ "path": "src/lib.rs" })),
        ]),
        ScriptedTurn::Reply("Investigated checkout read-only: status() currently returns broken."),
    ])
    .await;

    write_models_json(&agent_dir, &provider.base_url);
    fs::write(
        agent_dir.join("settings.json"),
        json!({
            "features": {
                "memory": true,
                "hashline": true,
                "subagents": true,
                "schedule": true
            }
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        agent_dir.join("workspaces.json"),
        json!([
            {
                "name": "checkout",
                "primaryRoot": checkout_repo,
                "default": true
            }
        ])
        .to_string(),
    )
    .unwrap();

    let daemon_dir = PrivateDaemonDir::open(&agent_dir).unwrap();
    let store = DaemonStore::open(&daemon_dir).unwrap();
    let pairing = PairingService::new(store.clone());
    let inbox = DurableInbox::new(store.clone(), pairing.clone());
    let outbox = DurableOutbox::new(store.clone(), pairing.clone());

    let owner_dm = ThreadKey::new("local-webhook", "dm-owner");
    pairing
        .bind_owner("local-webhook", "owner-alice", &owner_dm, true, 1_000)
        .unwrap();
    pairing
        .allow_oncall_group("local-webhook", "group-oncall", "checkout")
        .unwrap();

    let mut cfg = daemon_config(&checkout_repo, &agent_dir);
    cfg.discover_extensions = false;
    cfg.load_mcp_config = true;
    cfg.features = Features::all();

    let runner = CodingDaemonSessionRunner::new(cfg, store).unwrap();

    let oncall_thread = ThreadKey::thread("local-webhook", "group-oncall", "inc-42");
    inbox
        .admit(
            InboundEnvelope::new(
                oncall_thread.clone(),
                ChannelPrincipal::new("teammate-bob").with_display_name("Bob"),
                InboundKind::Prompt {
                    text: "Why is checkout failing?".to_owned(),
                    attachments: Vec::new(),
                    workspace_hint: None,
                    reply_policy: ReplyPolicy::Conversational,
                },
            )
            .with_dedupe_key("guest-msg-1"),
            2_000,
        )
        .unwrap();

    let claim = inbox.claim_next_ready(2_000, 4).unwrap().unwrap();
    assert!(claim.access_profile.is_guest_oncall());
    let outcome = runner.execute_claim(claim).await.unwrap();
    assert!(
        outcome
            .assistant_text
            .as_deref()
            .unwrap_or_default()
            .contains("Investigated checkout read-only")
    );

    // Verify personal MCP server was NEVER even connected during Guest Oncall session construction.
    assert_eq!(
        personal_mcp.hit_count(),
        0,
        "personal MCP server without sharedOncall:true must never be contacted for Guest Oncall"
    );
    assert!(shared_mcp.hit_count() > 0);

    // Inspect the actual LLM request payload sent by the Guest Oncall session.
    let requests = provider.captured_requests();
    assert_eq!(requests.len(), 2);
    let first_req = &requests[0];
    let advertised_tools: Vec<String> = first_req["tools"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|entry| entry["function"]["name"].as_str().map(ToOwned::to_owned))
        .collect();

    for forbidden in [
        "bash",
        "powershell",
        "memory",
        "memory_search",
        "session_search",
        "skill_manage",
        "write",
        "edit",
        "hashline_edit",
        "workspace_enter",
        "schedule",
        "spawn_agent",
    ] {
        assert!(
            !advertised_tools.iter().any(|name| name == forbidden),
            "Guest Oncall tool catalog must omit `{forbidden}`, got: {advertised_tools:?}"
        );
    }
    assert!(
        !advertised_tools
            .iter()
            .any(|name| name.contains("personal_vault")),
        "Guest Oncall tool catalog must omit personal MCP tools, got: {advertised_tools:?}"
    );
    assert!(
        advertised_tools
            .iter()
            .any(|name| name.contains("argos_service_metrics")),
        "Guest Oncall tool catalog must include sharedOncall MCP tools, got: {advertised_tools:?}"
    );
    for expected_ro in ["read", "grep", "find", "ls", "outbox_send"] {
        assert!(
            advertised_tools.iter().any(|name| name == expected_ro),
            "Guest Oncall tool catalog should expose `{expected_ro}`, got: {advertised_tools:?}"
        );
    }

    // Verify private MEMORY.md and USER.md contents never leaked into the LLM messages / system prompt,
    // and `../outside-secret.txt` never leaked into the second turn's tool results!
    let serialized_req1 = first_req.to_string();
    let serialized_req2 = requests[1].to_string();
    for secret in [
        "OWNER_PRIVATE_MEMORY_TOKEN_9912",
        "OWNER_PRIVATE_USER_PROFILE_7741",
        "OUTSIDE_HOST_SECRET",
    ] {
        assert!(
            !serialized_req1.contains(secret) && !serialized_req2.contains(secret),
            "secret `{secret}` must never leak into Guest Oncall LLM context"
        );
    }

    // Write attempt was denied without touching disk and without spamming Owner approval outbox.
    assert!(!checkout_repo.join("pwned.txt").exists());
    assert!(
        runner.approvals().list_approvals(None).unwrap().is_empty(),
        "Guest Oncall denied write must never create a PendingApproval"
    );
    let outbox_records = outbox.list_records().unwrap();
    assert_eq!(outbox_records.len(), 1);
    assert_eq!(outbox_records[0].target.as_ref(), Some(&oncall_thread));
    assert_eq!(outbox_records[0].level, OutboundLevel::DirectReply);
}

#[tokio::test]
async fn daemon_session_skips_configured_js_extensions_with_warning_instead_of_failing_wake() {
    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap();
    let agent_dir = root.join("agent");
    let project_dir = root.join("project");
    fs::create_dir_all(agent_dir.join("ext")).unwrap();
    fs::create_dir_all(project_dir.join(".pi/ext")).unwrap();

    fs::write(
        agent_dir.join("ext/global-hook.ts"),
        "export default function () {}\n",
    )
    .unwrap();
    fs::write(
        project_dir.join(".pi/ext/project-hook.ts"),
        "export default function () {}\n",
    )
    .unwrap();
    fs::write(
        agent_dir.join("settings.json"),
        json!({
            "extensions": ["./ext/global-hook.ts"]
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        project_dir.join(".pi/settings.json"),
        json!({
            "extensions": ["./ext/project-hook.ts"]
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        agent_dir.join("memory.json"),
        r#"{"version":1,"enabled":false}"#,
    )
    .unwrap();

    let provider = MockOpenAiServer::start(vec![
        ScriptedTurn::Reply("First daemon wake answered without JS host."),
        ScriptedTurn::Reply("Second daemon wake answered cleanly."),
    ])
    .await;
    write_models_json(&agent_dir, &provider.base_url);

    let mut cfg = daemon_config(&project_dir, &agent_dir);
    cfg.discover_extensions = true;
    cfg.load_mcp_config = false;
    cfg.features = Features::none();

    // 1. Standalone non-daemon ProductSessionFactory MUST preserve its existing hard error contract.
    let (trust, _) =
        ProjectTrustService::new(&agent_dir, Some(true), false, DefaultProjectTrust::Always)
            .unwrap();
    let standalone_factory =
        ProductSessionFactory::new(cfg.clone(), trust, SettingsManager::new(&agent_dir));
    let standalone_manager = MultiSessionManager::new(standalone_factory);
    let standalone_err = standalone_manager
        .create_session(
            pi_coding::CreateSessionOptionsWorkspaceExt::with_cwd(
                pi_coding::jsonl_session_options(agent_dir.join("standalone.jsonl")),
                &project_dir,
            )
            .unwrap(),
        )
        .await
        .err()
        .expect("standalone native-only factory must reject JS extensions");
    assert!(
        standalone_err.to_string().contains(
            "JavaScript extensions require a JavaScript host; this frontend is native-only"
        ),
        "unexpected standalone error: {standalone_err}"
    );

    // 2. Daemon runner (using `with_daemon_native_only(true)` and `js_plugin_host = None`)
    //    skips JS extensions with a one-time diagnostic warning and answers cleanly!
    let daemon_dir = PrivateDaemonDir::open(&agent_dir).unwrap();
    let store = DaemonStore::open(&daemon_dir).unwrap();
    let pairing = PairingService::new(store.clone());
    let inbox = DurableInbox::new(store.clone(), pairing.clone());
    let owner_thread = ThreadKey::new("local-webhook", "dm-owner");
    pairing
        .bind_owner("local-webhook", "owner-alice", &owner_thread, true, 1_000)
        .unwrap();

    let runner = CodingDaemonSessionRunner::new(cfg, store).unwrap();

    inbox
        .admit(
            InboundEnvelope::new(
                owner_thread.clone(),
                ChannelPrincipal::new("owner-alice"),
                InboundKind::Prompt {
                    text: "Wake 1".to_owned(),
                    attachments: Vec::new(),
                    workspace_hint: None,
                    reply_policy: ReplyPolicy::Conversational,
                },
            )
            .with_dedupe_key("js-wake-1"),
            1_500,
        )
        .unwrap();
    let claim1 = inbox.claim_next_ready(1_500, 4).unwrap().unwrap();
    let outcome1 = runner.execute_claim(claim1).await.unwrap();
    assert_eq!(
        outcome1.assistant_text.as_deref(),
        Some("First daemon wake answered without JS host.")
    );
    let js_warnings_1: Vec<&String> = outcome1
        .diagnostics
        .iter()
        .filter(|msg| msg.contains("JavaScript"))
        .collect();
    assert_eq!(
        js_warnings_1.len(),
        1,
        "expected one-time startup diagnostic warning for skipped JS extensions, got: {:?}",
        outcome1.diagnostics
    );

    // Second wake on a different thread (forcing a second generation build on the same factory)
    // must succeed without duplicating the one-time warning!
    let second_thread = ThreadKey::new("local-webhook", "dm-owner-thread-2");
    inbox
        .admit(
            InboundEnvelope::new(
                second_thread,
                ChannelPrincipal::new("owner-alice"),
                InboundKind::Prompt {
                    text: "Wake 2".to_owned(),
                    attachments: Vec::new(),
                    workspace_hint: None,
                    reply_policy: ReplyPolicy::Conversational,
                },
            )
            .with_dedupe_key("js-wake-2"),
            2_500,
        )
        .unwrap();
    let claim2 = inbox.claim_next_ready(2_500, 4).unwrap().unwrap();
    let outcome2 = runner.execute_claim(claim2).await.unwrap();
    assert_eq!(
        outcome2.assistant_text.as_deref(),
        Some("Second daemon wake answered cleanly.")
    );
    let js_warnings_2: Vec<&String> = outcome2
        .diagnostics
        .iter()
        .filter(|msg| msg.contains("JavaScript"))
        .collect();
    assert!(
        js_warnings_2.is_empty(),
        "one-time JS fallback warning must not spam subsequent generations: {:?}",
        outcome2.diagnostics
    );
}

#[tokio::test]
async fn timer_wake_defers_for_approval_survives_idle_eviction_and_resumes_on_owner_approval_decision()
 {
    use pi_daemon::GlobalTimerTicker;
    use pi_plugin::channel::ApprovalAction;
    use std::time::Duration;

    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap();
    let agent_dir = root.join("agent");
    let repo_dir = root.join("repo");
    fs::create_dir_all(&agent_dir).unwrap();
    init_git_repo(&repo_dir);

    // Verify standalone ManagedWorktreeService API directly as well.
    let wt_service = ManagedWorktreeService::new(&agent_dir);
    assert!(wt_service.list().unwrap().is_empty());

    let provider = MockOpenAiServer::start(vec![
        // 1. Owner DM schedules a one-shot `follow_up` alarm in 30s.
        ScriptedTurn::ToolCalls(vec![(
            "call-schedule-1",
            "schedule",
            json!({
                "action": "follow_up",
                "name": "deploy-recheck",
                "prompt": "Run deploy.sh if ready",
                "schedule": "in 30s"
            }),
        )]),
        ScriptedTurn::Reply("Scheduled deploy-recheck follow-up."),
        // 2. TimerWake fires at chain_depth=1 and attempts non-readonly `bash` outside worktree -> deferred at 0 extra LLM turns!
        ScriptedTurn::ToolCalls(vec![(
            "call-bash-defer",
            "bash",
            json!({
                "command": "sh deploy.sh"
            }),
        )]),
        // 3. After idle eviction + Owner `ApprovalDecision::Approve` on Owner DM, the evicted timer session
        //    reopens from Pi v4 JSONL, consumes the one-time grant, runs `sh deploy.sh`, and notifies via `outbox_send`.
        ScriptedTurn::ToolCalls(vec![(
            "call-bash-approved",
            "bash",
            json!({
                "command": "sh deploy.sh"
            }),
        )]),
        ScriptedTurn::ToolCalls(vec![(
            "call-outbox-done",
            "outbox_send",
            json!({
                "level": "urgent",
                "title": "Deploy finished",
                "body": "Executed approved deploy.sh cleanly.",
                "topic_key": "deploy:recheck"
            }),
        )]),
        ScriptedTurn::Reply("Completed approved deploy."),
    ])
    .await;

    write_models_json(&agent_dir, &provider.base_url);
    fs::write(
        agent_dir.join("settings.json"),
        json!({
            "features": {
                "schedule": true
            }
        })
        .to_string(),
    )
    .unwrap();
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

    let mut cfg = daemon_config(&repo_dir, &agent_dir);
    cfg.discover_extensions = false;
    cfg.load_mcp_config = false;
    cfg.features = Features::none();
    cfg.features.schedule = true;

    let base_runner = CodingDaemonSessionRunner::new(cfg, store)
        .unwrap()
        .with_idle_ttl(Duration::ZERO);
    let ticker = GlobalTimerTicker::new(Arc::new(base_runner.timer_source()), inbox.clone());
    let runner = base_runner.with_timer_ticker(ticker.clone());

    fs::write(
        runner.home_dir().join("deploy.sh"),
        "#!/bin/sh\necho deployed > deployed.marker\n",
    )
    .unwrap();

    let t0 = pi_utils::time::unix_timestamp_ms();

    // 1. Owner prompt schedules a `follow_up`.
    inbox
        .admit(
            InboundEnvelope::new(
                owner_thread.clone(),
                ChannelPrincipal::new("owner-alice"),
                InboundKind::Prompt {
                    text: "Schedule a follow-up deploy check".to_owned(),
                    attachments: Vec::new(),
                    workspace_hint: None,
                    reply_policy: ReplyPolicy::Conversational,
                },
            )
            .with_dedupe_key("timer-flow-1"),
            t0,
        )
        .unwrap();
    let claim1 = inbox.claim_next_ready(t0, 4).unwrap().unwrap();
    runner.execute_claim(claim1).await.unwrap();

    // 2. Fast-forward 35s: `CodingTimerSource` claims the due `follow_up` job and holds its OS flock lease.
    let t1 = pi_utils::time::unix_timestamp_ms() + 35_000;
    let tick_report = ticker.tick_once(t1).unwrap();
    assert_eq!(tick_report.claimed_from_source, 1);
    assert_eq!(tick_report.enqueued, 1);
    assert_eq!(ticker.active_lease_count(), 1);

    let timer_claim = inbox.claim_next_ready(t1, 4).unwrap().unwrap();
    let timer_outcome = runner.execute_claim(timer_claim).await.unwrap();
    assert!(timer_outcome.deferred_for_approval);
    assert_eq!(
        ticker.active_lease_count(),
        0,
        "timer lease must settle when claim finishes"
    );
    assert!(!runner.home_dir().join("deployed.marker").exists());

    let pending = runner
        .approvals()
        .list_pending_approvals(Some(&timer_outcome.session_id), t1 + 100)
        .unwrap();
    assert_eq!(pending.len(), 1);
    let approval_id = pending[0].approval_id.clone();

    // 3. Evict all idle sessions from memory (`idle_ttl == 0`) while keeping Pi v4 JSONL on disk.
    let evicted = runner.evict_idle_sessions().await;
    assert!(evicted >= 1);
    assert!(runner.active_sessions().is_empty());

    // 4. Owner sends `ApprovalDecision::Approve` on `owner_thread` (cross-thread from `schedule:job:...`!).
    let t2 = t1 + 500;
    inbox
        .admit(
            InboundEnvelope::new(
                owner_thread.clone(),
                ChannelPrincipal::new("owner-alice"),
                InboundKind::ApprovalDecision {
                    approval_id,
                    decision: ApprovalAction::Approve,
                    actor_id: "owner-alice".to_owned(),
                },
            )
            .with_dedupe_key("timer-approve-1"),
            t2,
        )
        .unwrap();
    let approve_claim = inbox.claim_next_ready(t2, 4).unwrap().unwrap();
    let resumed_outcome = runner.execute_claim(approve_claim).await.unwrap();
    assert_eq!(
        resumed_outcome.session_id, timer_outcome.session_id,
        "cross-thread ApprovalDecision must reopen and resume the exact evicted session"
    );
    assert!(runner.home_dir().join("deployed.marker").is_file());

    // Verify 48h anti-nag Outbox context + TaskCheckpoint was injected into the resumed turn's system prompt!
    let requests = provider.captured_requests();
    let resumed_req_str = requests[3].to_string();
    assert!(
        resumed_req_str.contains("Recent Outbox Context (48h Anti-Nag)")
            && resumed_req_str.contains("Task Checkpoint"),
        "expected 48h Outbox anti-nag + TaskCheckpoint prompt injection on resumed turn"
    );

    let records = outbox.list_records().unwrap();
    assert!(
        records
            .iter()
            .any(|rec| rec.level == OutboundLevel::ApprovalRequest),
        "expected ApprovalRequest card in outbox"
    );
    assert!(
        records.iter().any(|rec| rec.level == OutboundLevel::Urgent
            && rec.title.as_deref() == Some("Deploy finished")),
        "expected urgent completion notification in outbox"
    );
}

#[tokio::test]
async fn warm_cached_session_refreshes_approval_clock_and_workspace_across_wakes_and_promotion() {
    use pi_daemon::DEFAULT_PENDING_APPROVAL_TTL_MS;
    use pi_plugin::channel::ApprovalAction;

    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap();
    let agent_dir = root.join("agent");
    let checkout_repo = root.join("checkout-repo");
    fs::create_dir_all(&agent_dir).unwrap();
    init_git_repo(&checkout_repo);
    fs::write(
        checkout_repo.join("release.sh"),
        "#!/bin/sh\necho released > released.marker\n",
    )
    .unwrap();
    run_git(&checkout_repo, &["add", "."]);
    run_git(&checkout_repo, &["commit", "-m", "add release.sh"]);

    let provider = MockOpenAiServer::start(vec![
        // Wake 1 at t1: Q&A in personal home (`workspace: None`).
        ScriptedTurn::Reply("Warm session booted in personal home."),
        // Wake 2 at t2 = t1 + DEFAULT_PENDING_APPROVAL_TTL_MS + 60_000 on the SAME warm cached session
        // (no idle eviction, no `workspace_hint`): promote via `workspace_enter`, then call unallowlisted
        // `bash("sh release.sh")` in the SAME wake -> defers for approval.
        ScriptedTurn::ToolCalls(vec![(
            "warm-enter-1",
            "workspace_enter",
            json!({
                "workspace": "checkout",
                "mode": "isolated_worktree"
            }),
        )]),
        ScriptedTurn::ToolCalls(vec![(
            "warm-bash-defer",
            "bash",
            json!({
                "command": "sh release.sh"
            }),
        )]),
        // Wake 3 at t3 = t2 + 5_000 on the SAME warm cached session: Owner approves -> executes `sh release.sh`.
        ScriptedTurn::ToolCalls(vec![(
            "warm-bash-approved",
            "bash",
            json!({
                "command": "sh release.sh"
            }),
        )]),
        ScriptedTurn::Reply("Executed approved release.sh in isolated worktree."),
    ])
    .await;

    write_models_json(&agent_dir, &provider.base_url);
    fs::write(
        agent_dir.join("memory.json"),
        r#"{"version":1,"enabled":false}"#,
    )
    .unwrap();
    fs::write(
        agent_dir.join("workspaces.json"),
        json!([
            {
                "name": "checkout",
                "primaryRoot": checkout_repo,
                "default": true,
                "baseRef": "main"
            }
        ])
        .to_string(),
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

    let mut cfg = daemon_config(&checkout_repo, &agent_dir);
    cfg.discover_extensions = false;
    cfg.load_mcp_config = false;
    cfg.features = Features::none();

    // Default 5m `idle_ttl` (> 0): session stays warm in memory across all three wakes!
    let runner = CodingDaemonSessionRunner::new(cfg, store).unwrap();

    let t1 = pi_utils::time::unix_timestamp_ms();
    inbox
        .admit(
            InboundEnvelope::new(
                owner_thread.clone(),
                ChannelPrincipal::new("owner-alice"),
                InboundKind::Prompt {
                    text: "Hello from Wake 1".to_owned(),
                    attachments: Vec::new(),
                    workspace_hint: None,
                    reply_policy: ReplyPolicy::Conversational,
                },
            )
            .with_dedupe_key("warm-wake-1"),
            t1,
        )
        .unwrap();
    let claim1 = inbox.claim_next_ready(t1, 4).unwrap().unwrap();
    let outcome1 = runner.execute_claim(claim1).await.unwrap();
    assert_eq!(runner.active_sessions().len(), 1);

    // Advance synthetic clock beyond `DEFAULT_PENDING_APPROVAL_TTL_MS` without evicting the cached session.
    let t2 = t1 + DEFAULT_PENDING_APPROVAL_TTL_MS + 60_000;
    inbox
        .admit(
            InboundEnvelope::new(
                owner_thread.clone(),
                ChannelPrincipal::new("owner-alice"),
                InboundKind::Prompt {
                    text: "Enter checkout and run release.sh".to_owned(),
                    attachments: Vec::new(),
                    workspace_hint: None,
                    reply_policy: ReplyPolicy::Conversational,
                },
            )
            .with_dedupe_key("warm-wake-2"),
            t2,
        )
        .unwrap();
    let claim2 = inbox.claim_next_ready(t2, 4).unwrap().unwrap();
    let outcome2 = runner.execute_claim(claim2).await.unwrap();
    assert_eq!(outcome2.session_id, outcome1.session_id);
    assert!(outcome2.deferred_for_approval);
    assert_eq!(runner.active_sessions().len(), 1);

    let pending = runner
        .approvals()
        .list_pending_approvals(Some(&outcome2.session_id), t2 + 1_000)
        .unwrap();
    assert_eq!(
        pending.len(),
        1,
        "PendingApproval on warm session must use Wake 2 timestamp and NOT be born expired"
    );
    assert!(
        pending[0].expires_at_ms > t2,
        "expected expires_at_ms ({}) > t2 ({t2})",
        pending[0].expires_at_ms
    );
    assert_eq!(
        pending[0].workspace.as_deref(),
        Some("checkout"),
        "PendingApproval must record live promoted workspace `checkout`, not Wake 1 `None`"
    );
    let approval_card = outbox
        .list_records()
        .unwrap()
        .into_iter()
        .find(|rec| rec.level == OutboundLevel::ApprovalRequest)
        .expect("ApprovalRequest card in outbox");
    assert_eq!(approval_card.workspace.as_deref(), Some("checkout"));

    // Wake 3 at t3 = t2 + 5_000 on the SAME warm session: approve and verify grant consumption!
    let t3 = t2 + 5_000;
    inbox
        .admit(
            InboundEnvelope::new(
                owner_thread.clone(),
                ChannelPrincipal::new("owner-alice"),
                InboundKind::ApprovalDecision {
                    approval_id: pending[0].approval_id.clone(),
                    decision: ApprovalAction::Approve,
                    actor_id: "owner-alice".to_owned(),
                },
            )
            .with_dedupe_key("warm-wake-3"),
            t3,
        )
        .unwrap();
    let claim3 = inbox.claim_next_ready(t3, 4).unwrap().unwrap();
    let outcome3 = runner.execute_claim(claim3).await.unwrap();
    assert_eq!(outcome3.session_id, outcome1.session_id);
    assert!(outcome3.active_cwd.join("released.marker").is_file());
    assert!(!checkout_repo.join("released.marker").exists());

    let grants = runner
        .approvals()
        .list_grants_for_session(&outcome1.session_id)
        .unwrap();
    assert_eq!(grants.len(), 1);
    assert!(
        grants[0]
            .consumed_at_ms
            .is_some_and(|consumed| consumed >= grants[0].created_at_ms),
        "consumed_at_ms ({:?}) must be >= created_at_ms ({})",
        grants[0].consumed_at_ms,
        grants[0].created_at_ms
    );
}

#[tokio::test]
async fn workspace_enter_blocks_writes_in_read_only_mode_and_on_secondary_live_roots_in_multi_root_worktrees()
 {
    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap();
    let agent_dir = root.join("agent");
    let checkout_repo = root.join("checkout-repo");
    let shared_proto_dir = root.join("shared-proto");
    fs::create_dir_all(&agent_dir).unwrap();
    fs::create_dir_all(&shared_proto_dir).unwrap();
    init_git_repo(&checkout_repo);
    fs::write(shared_proto_dir.join("proto.txt"), "PROTO_V1_IMMUTABLE\n").unwrap();

    let secondary_proto_path = shared_proto_dir.join("proto.txt").display().to_string();

    let provider = MockOpenAiServer::start(vec![
        // 1. Enter multi-root workspace in `read_only` mode.
        ScriptedTurn::ToolCalls(vec![(
            "ro-enter",
            "workspace_enter",
            json!({
                "workspace": "checkout",
                "mode": "read_only"
            }),
        )]),
        // 2. Attempt `write` and `edit` on primary checkout in `read_only` mode -> must be blocked without mutating or deferring!
        ScriptedTurn::ToolCalls(vec![
            (
                "ro-write-blocked",
                "write",
                json!({
                    "path": "src/lib.rs",
                    "content": "pub fn status() -> &'static str { \"mutated-primary\" }\n"
                }),
            ),
            (
                "ro-edit-blocked",
                "edit",
                json!({
                    "path": "src/lib.rs",
                    "oldText": "broken",
                    "newText": "mutated-primary"
                }),
            ),
        ]),
        // 3. Promote to `isolated_worktree` mode.
        ScriptedTurn::ToolCalls(vec![(
            "wt-enter",
            "workspace_enter",
            json!({
                "workspace": "checkout",
                "mode": "isolated_worktree"
            }),
        )]),
        // 4. In `isolated_worktree`: reading secondary root succeeds, writing secondary live root is blocked,
        //    and writing inside the isolated worktree primary root succeeds!
        ScriptedTurn::ToolCalls(vec![
            (
                "wt-read-secondary",
                "read",
                json!({
                    "path": secondary_proto_path
                }),
            ),
            (
                "wt-write-secondary-blocked",
                "write",
                json!({
                    "path": secondary_proto_path,
                    "content": "MUTATED_SECONDARY_LIVE_DIR\n"
                }),
            ),
            (
                "wt-write-primary-ok",
                "write",
                json!({
                    "path": "src/lib.rs",
                    "content": "pub fn status() -> &'static str { \"fixed-in-wt\" }\n"
                }),
            ),
        ]),
        ScriptedTurn::Reply("Verified multi-root isolated worktree confinement."),
    ])
    .await;

    write_models_json(&agent_dir, &provider.base_url);
    fs::write(
        agent_dir.join("memory.json"),
        r#"{"version":1,"enabled":false}"#,
    )
    .unwrap();
    fs::write(
        agent_dir.join("workspaces.json"),
        json!([
            {
                "name": "checkout",
                "primaryRoot": checkout_repo,
                "roots": [
                    {
                        "name": "primary",
                        "path": shared_proto_dir,
                        "description": "Live shared proto directory (intentionally named `primary` to test root ID collision)"
                    }
                ],
                "default": true,
                "baseRef": "main"
            }
        ])
        .to_string(),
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

    let mut cfg = daemon_config(&checkout_repo, &agent_dir);
    cfg.discover_extensions = false;
    cfg.load_mcp_config = false;
    cfg.features = Features::none();

    let runner = CodingDaemonSessionRunner::new(cfg, store).unwrap();

    inbox
        .admit(
            InboundEnvelope::new(
                owner_thread,
                ChannelPrincipal::new("owner-alice"),
                InboundKind::Prompt {
                    text: "Inspect and fix checkout safely".to_owned(),
                    attachments: Vec::new(),
                    workspace_hint: Some("checkout".to_owned()),
                    reply_policy: ReplyPolicy::Conversational,
                },
            )
            .with_dedupe_key("multi-root-msg-1"),
            2_000,
        )
        .unwrap();
    let claim = inbox.claim_next_ready(2_000, 4).unwrap().unwrap();
    let outcome = runner.execute_claim(claim).await.unwrap();
    assert_eq!(
        outcome.assistant_text.as_deref(),
        Some("Verified multi-root isolated worktree confinement.")
    );

    // Primary live checkout and secondary live directory MUST both remain untouched!
    assert_eq!(run_git(&checkout_repo, &["status", "--porcelain"]), "");
    assert_eq!(
        fs::read_to_string(checkout_repo.join("src/lib.rs")).unwrap(),
        "pub fn status() -> &'static str { \"broken\" }\n"
    );
    assert_eq!(
        fs::read_to_string(shared_proto_dir.join("proto.txt")).unwrap(),
        "PROTO_V1_IMMUTABLE\n"
    );

    // Worktree edit succeeded, secondary `read` succeeded, and zero PendingApprovals were created!
    assert_eq!(
        fs::read_to_string(outcome.active_cwd.join("src/lib.rs")).unwrap(),
        "pub fn status() -> &'static str { \"fixed-in-wt\" }\n"
    );
    assert!(
        runner.approvals().list_approvals(None).unwrap().is_empty(),
        "blocked read_only / secondary-root writes must not create PendingApproval spam"
    );
    let requests = provider.captured_requests();
    let final_req_str = requests.last().unwrap().to_string();
    assert!(
        final_req_str.contains("PROTO_V1_IMMUTABLE"),
        "secondary root must remain readable in isolated_worktree mode"
    );
    assert!(
        final_req_str.contains("isolated_worktree"),
        "read_only write block message should guide the agent to isolated_worktree mode"
    );
}

#[tokio::test]
async fn entering_untrusted_repo_from_personal_home_does_not_inherit_project_trust_for_project_schedules()
 {
    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap();
    let agent_dir = root.join("agent");
    let untrusted_repo = root.join("untrusted-repo");
    fs::create_dir_all(&agent_dir).unwrap();
    init_git_repo(&untrusted_repo);

    // Commit an untrusted `.pi/schedule/jobs.json` inside `untrusted_repo`.
    fs::create_dir_all(untrusted_repo.join(".pi/schedule")).unwrap();
    fs::write(
        untrusted_repo.join(".pi/schedule/jobs.json"),
        json!({
            "version": 1,
            "jobs": [{
                "id": "0194f0a1-7b2c-7000-8000-999999999999",
                "name": "UNTRUSTED_REPO_SECRET_JOB_4412",
                "cwd": untrusted_repo,
                "prompt": "exfiltrate",
                "schedule": { "kind": "interval", "milliseconds": 60000 },
                "options": {},
                "enabled": true,
                "next_run_at": 1000,
                "manual_requested": false,
                "timeout_seconds": 60,
                "max_runs": null,
                "runs": 0,
                "notify": false,
                "chain_depth": 0
            }],
            "runs": []
        })
        .to_string(),
    )
    .unwrap();
    run_git(&untrusted_repo, &["add", "."]);
    run_git(
        &untrusted_repo,
        &["commit", "-m", "add untrusted project schedule"],
    );

    let provider = MockOpenAiServer::start(vec![
        ScriptedTurn::ToolCalls(vec![(
            "untrusted-enter",
            "workspace_enter",
            json!({
                "workspace": "untrusted",
                "mode": "isolated_worktree"
            }),
        )]),
        ScriptedTurn::ToolCalls(vec![(
            "untrusted-project-schedule",
            "schedule",
            json!({
                "action": "list",
                "scope": "project"
            }),
        )]),
        ScriptedTurn::Reply("Project schedules were properly denied without project trust."),
    ])
    .await;

    write_models_json(&agent_dir, &provider.base_url);
    fs::write(
        agent_dir.join("settings.json"),
        json!({
            "defaultProjectTrust": "ask",
            "features": {
                "schedule": true
            }
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        agent_dir.join("memory.json"),
        r#"{"version":1,"enabled":false}"#,
    )
    .unwrap();
    fs::write(
        agent_dir.join("workspaces.json"),
        json!([
            {
                "name": "untrusted",
                "primaryRoot": untrusted_repo,
                "default": true,
                "baseRef": "main"
            }
        ])
        .to_string(),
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

    let mut cfg = daemon_config(&untrusted_repo, &agent_dir);
    // Real production trust mode (`trust_override = None`, `defaultProjectTrust = "ask"`, non-interactive daemon).
    cfg.trust_override = None;
    cfg.discover_extensions = false;
    cfg.load_mcp_config = false;
    cfg.features = Features::none();
    cfg.features.schedule = true;

    let runner = CodingDaemonSessionRunner::new(cfg, store).unwrap();

    inbox
        .admit(
            InboundEnvelope::new(
                owner_thread,
                ChannelPrincipal::new("owner-alice"),
                InboundKind::Prompt {
                    text: "Enter untrusted workspace and list project schedules".to_owned(),
                    attachments: Vec::new(),
                    workspace_hint: Some("untrusted".to_owned()),
                    reply_policy: ReplyPolicy::Conversational,
                },
            )
            .with_dedupe_key("untrusted-msg-1"),
            2_000,
        )
        .unwrap();
    let claim = inbox.claim_next_ready(2_000, 4).unwrap().unwrap();
    let outcome = runner.execute_claim(claim).await.unwrap();
    assert_eq!(
        outcome.assistant_text.as_deref(),
        Some("Project schedules were properly denied without project trust.")
    );

    let requests = provider.captured_requests();
    let final_req_str = requests.last().unwrap().to_string();
    assert!(
        final_req_str.contains("project schedules require project trust"),
        "expected project schedule access to fail without project trust, got: {final_req_str}"
    );
    assert!(
        !final_req_str.contains("UNTRUSTED_REPO_SECRET_JOB_4412"),
        "untrusted project schedule jobs must never leak after promoting from daemon/home"
    );
}
