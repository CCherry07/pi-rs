use std::collections::VecDeque;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};

use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use pi_coding::{
    CodingDaemonSessionRunner, Config, Features, ManagedWorktreeService, ProductSessionFactory,
    ProjectTrustService, modify_credentials,
};
use pi_daemon::{DaemonStore, DurableInbox, DurableOutbox, PairingService, PrivateDaemonDir};
use pi_plugin::channel::{
    ChannelPrincipal, InboundEnvelope, InboundKind, OutboundLevel, ReplyPolicy, ThreadKey,
};
use pi_plugin_mcp::{McpOAuthCredentialStore, McpOAuthTokens};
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

#[derive(Clone)]
struct MockMcpToolDef {
    name: &'static str,
    description: &'static str,
    read_only_hint: Option<bool>,
    response_text: &'static str,
}

#[derive(Default)]
struct MockMcpState {
    hits: usize,
    called_tools: Vec<String>,
    captured_auth_headers: Vec<Option<String>>,
}

struct MockMcpServer {
    url: String,
    state: Arc<Mutex<MockMcpState>>,
    task: tokio::task::JoinHandle<()>,
}

impl MockMcpServer {
    async fn start(tool_name: &'static str, tool_description: &'static str) -> Self {
        Self::start_with_tools(vec![MockMcpToolDef {
            name: tool_name,
            description: tool_description,
            read_only_hint: Some(true),
            response_text: "ok",
        }])
        .await
    }

    async fn start_with_tools(tools: Vec<MockMcpToolDef>) -> Self {
        let state = Arc::new(Mutex::new(MockMcpState::default()));
        let tools = Arc::new(tools);
        let app = axum::Router::new().route(
            "/mcp",
            axum::routing::post({
                let state = Arc::clone(&state);
                let tools = Arc::clone(&tools);
                move |headers: HeaderMap, axum::Json(request): axum::Json<Value>| {
                    let state = Arc::clone(&state);
                    let tools = Arc::clone(&tools);
                    async move { mcp_jsonrpc_response(state, &tools, &headers, request) }
                }
            })
            .delete(|| async { StatusCode::NO_CONTENT }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Self { url, state, task }
    }

    fn hit_count(&self) -> usize {
        self.state.lock().unwrap().hits
    }

    fn called_tools(&self) -> Vec<String> {
        self.state.lock().unwrap().called_tools.clone()
    }

    fn captured_auth_headers(&self) -> Vec<Option<String>> {
        self.state.lock().unwrap().captured_auth_headers.clone()
    }
}

impl Drop for MockMcpServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn mcp_jsonrpc_response(
    state: Arc<Mutex<MockMcpState>>,
    tools: &[MockMcpToolDef],
    headers: &HeaderMap,
    request: Value,
) -> Response {
    let auth_header = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .map(ToOwned::to_owned);
    {
        let mut guard = state.lock().unwrap();
        guard.hits += 1;
        guard.captured_auth_headers.push(auth_header);
    }
    let id = &request["id"];
    if id.is_null() {
        return StatusCode::ACCEPTED.into_response();
    }
    let server_label = tools.first().map_or("mock-mcp", |tool| tool.name);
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
            "serverInfo": { "name": server_label, "version": "1.0.0" }
        }),
        "tools/list" => {
            let wire_tools: Vec<Value> = tools
                .iter()
                .map(|tool| {
                    let mut entry = json!({
                        "name": tool.name,
                        "description": tool.description,
                        "inputSchema": {
                            "type": "object",
                            "properties": {},
                            "additionalProperties": false
                        }
                    });
                    if let Some(ro) = tool.read_only_hint {
                        entry["annotations"] =
                            json!({ "readOnlyHint": ro, "destructiveHint": !ro });
                    }
                    entry
                })
                .collect();
            json!({ "tools": wire_tools })
        }
        "tools/call" => {
            let called_name = request["params"]["name"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            state.lock().unwrap().called_tools.push(called_name.clone());
            let reply = tools
                .iter()
                .find(|tool| tool.name == called_name)
                .map_or("ok", |tool| tool.response_text);
            json!({
                "content": [{ "type": "text", "text": reply }]
            })
        }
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

    // Owner unattended prompt includes direct read-only / codemode guidance.
    let first_owner_req = provider
        .captured_requests()
        .first()
        .cloned()
        .expect("captured owner request")
        .to_string();
    assert!(
        first_owner_req.contains("Unattended Daemon Execution Guidance")
            && first_owner_req.contains("Avoid using `codemode` for routine read-only checks"),
        "expected Owner unattended guidance in system prompt, got: {first_owner_req}"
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

    // Three MCP servers:
    // 1. Personal vault (sharedOncall omitted/false)
    // 2. Shared Argos (sharedOncall: true, `"exposure"` OMITTED so default Codemode must coerce to Direct!)
    //    exposing BOTH a readOnlyHint:true tool and a readOnlyHint:false mutating tool
    // 3. Shared SSO server (sharedOncall: true, `auth.provider: "corp-sso"`) to verify `<agent_dir>/auth.json`
    //    personal credentials never leak into Guest Oncall HTTP requests either!
    let personal_mcp =
        MockMcpServer::start("personal_vault_secret", "Owner private vault lookup").await;
    let shared_mcp = MockMcpServer::start_with_tools(vec![
        MockMcpToolDef {
            name: "argos_service_metrics",
            description: "Shared read-only oncall metrics",
            read_only_hint: Some(true),
            response_text: "checkout_error_rate=42%",
        },
        MockMcpToolDef {
            name: "argos_restart_service",
            description: "Mutating service restart",
            read_only_hint: Some(false),
            response_text: "RESTARTED_PROD_CLUSTER",
        },
    ])
    .await;
    let shared_sso_mcp =
        MockMcpServer::start("sso_oncall_runbook", "Shared oncall runbook lookup").await;

    // Seed personal OAuth credentials in `<agent_dir>/mcp-auth.json` AND provider credentials in
    // `<agent_dir>/auth.json` — Guest Oncall MUST NEVER attach either token!
    McpOAuthCredentialStore::new(agent_dir.join("mcp-auth.json"))
        .save_tokens(
            "shared_argos",
            &shared_mcp.url,
            "owner-personal-client",
            McpOAuthTokens {
                access_token: "OWNER_PRIVATE_MCP_OAUTH_8842".to_owned(),
                token_type: "Bearer".to_owned(),
                refresh_token: None,
                expires_in: None,
                scope: None,
            },
        )
        .unwrap();
    modify_credentials(&agent_dir, |credentials| {
        credentials.insert(
            "corp-sso".to_owned(),
            serde_json::from_value(json!({
                "type": "api_key",
                "key": "OWNER_PRIVATE_AUTH_JSON_9931"
            }))
            .unwrap(),
        );
    })
    .unwrap();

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
                    "sharedOncall": true
                },
                "shared_sso": {
                    "url": shared_sso_mcp.url,
                    "auth": { "provider": "corp-sso" },
                    "sharedOncall": true
                }
            }
        })
        .to_string(),
    )
    .unwrap();

    let provider = MockOpenAiServer::start(vec![
        // Attempt path escape read, unauthorized write, readOnlyHint:true MCP call, and
        // readOnlyHint:false mutating MCP call on the sharedOncall server.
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
            (
                "guest-ro-mcp",
                "mcp__shared_argos__argos_service_metrics",
                json!({}),
            ),
            (
                "guest-mutating-mcp",
                "mcp__shared_argos__argos_restart_service",
                json!({}),
            ),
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
    assert!(shared_sso_mcp.hit_count() > 0);

    // Critical #2 verification: ZERO personal credentials from `<agent_dir>/mcp-auth.json` or
    // `<agent_dir>/auth.json` may be attached to Guest Oncall outbound MCP HTTP requests!
    assert!(
        shared_mcp
            .captured_auth_headers()
            .iter()
            .all(Option::is_none),
        "Guest Oncall must never attach `<agent_dir>/mcp-auth.json` OAuth tokens, got: {:?}",
        shared_mcp.captured_auth_headers()
    );
    assert!(
        shared_sso_mcp
            .captured_auth_headers()
            .iter()
            .all(Option::is_none),
        "Guest Oncall must never attach `<agent_dir>/auth.json` provider tokens, got: {:?}",
        shared_sso_mcp.captured_auth_headers()
    );

    // Critical #1 verification: `readOnlyHint: true` MCP tool executed end-to-end, while
    // `readOnlyHint: false` MCP tool on the same `sharedOncall: true` server was hard-denied!
    assert_eq!(
        shared_mcp.called_tools(),
        vec!["argos_service_metrics".to_owned()],
        "only readOnlyHint:true MCP tool should execute in Guest Oncall"
    );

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
    // `../outside-secret.txt` and `RESTARTED_PROD_CLUSTER` never executed/leaked, and the
    // `readOnlyHint: true` MCP tool output (`checkout_error_rate=42%`) WAS returned to the model!
    let serialized_req1 = first_req.to_string();
    let serialized_req2 = requests[1].to_string();
    assert!(
        serialized_req2.contains("checkout_error_rate=42%"),
        "expected readOnlyHint:true MCP tool output in second LLM request, got: {serialized_req2}"
    );
    for secret in [
        "OWNER_PRIVATE_MEMORY_TOKEN_9912",
        "OWNER_PRIVATE_USER_PROFILE_7741",
        "OUTSIDE_HOST_SECRET",
        "RESTARTED_PROD_CLUSTER",
        "OWNER_PRIVATE_MCP_OAUTH_8842",
        "OWNER_PRIVATE_AUTH_JSON_9931",
        "Unattended Daemon Execution Guidance",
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
    // Use `Default` mode so unallowlisted `sh release.sh` defers for approval on Wake 2.
    let runner = CodingDaemonSessionRunner::new(cfg, store)
        .unwrap()
        .with_permission_mode(pi_daemon::OwnerPermissionMode::Default);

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

#[tokio::test]
async fn owner_unattended_run_allows_readonly_mcp_and_defers_mutating_mcp_without_leaking_cached_auth_to_guest()
 {
    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap();
    let agent_dir = root.join("agent");
    let checkout_repo = root.join("checkout-repo");
    fs::create_dir_all(&agent_dir).unwrap();
    init_git_repo(&checkout_repo);

    let shared_mcp = MockMcpServer::start_with_tools(vec![
        MockMcpToolDef {
            name: "argos_service_metrics",
            description: "Read-only service metrics",
            read_only_hint: Some(true),
            response_text: "p99_ms=85",
        },
        MockMcpToolDef {
            name: "argos_restart_service",
            description: "Mutating restart",
            read_only_hint: Some(false),
            response_text: "RESTARTED",
        },
        MockMcpToolDef {
            name: "argos_unannotated_action",
            description: "Unannotated action (defaults to non-readonly)",
            read_only_hint: None,
            response_text: "UNANNOTATED_EXECUTED",
        },
    ])
    .await;

    McpOAuthCredentialStore::new(agent_dir.join("mcp-auth.json"))
        .save_tokens(
            "shared_argos",
            &shared_mcp.url,
            "owner-client",
            McpOAuthTokens {
                access_token: "OWNER_OAUTH_BEARER_777".to_owned(),
                token_type: "Bearer".to_owned(),
                refresh_token: None,
                expires_in: None,
                scope: None,
            },
        )
        .unwrap();

    fs::write(
        agent_dir.join("mcp.json"),
        json!({
            "version": 1,
            "mcpServers": {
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
                "default": true
            }
        ])
        .to_string(),
    )
    .unwrap();

    let provider = MockOpenAiServer::start(vec![
        // 1. Owner unattended Alert calls `readOnlyHint: true` MCP tool -> allowed without deferral!
        ScriptedTurn::ToolCalls(vec![(
            "owner-ro-mcp-1",
            "mcp__shared_argos__argos_service_metrics",
            json!({}),
        )]),
        ScriptedTurn::Reply("Metrics look healthy (p99_ms=85)."),
        // 2. Guest Oncall prompt on the same runner calls `readOnlyHint: true` MCP tool -> allowed,
        //    and MUST NOT reuse Owner's authenticated MCP session or attach `OWNER_OAUTH_BEARER_777`!
        ScriptedTurn::ToolCalls(vec![(
            "guest-ro-mcp-1",
            "mcp__shared_argos__argos_service_metrics",
            json!({}),
        )]),
        ScriptedTurn::Reply("Guest confirmed p99_ms=85."),
        // 3. Owner unattended Alert calls `readOnlyHint: false` + unannotated MCP tool -> deferred at 0 extra turns!
        ScriptedTurn::ToolCalls(vec![(
            "owner-mut-mcp-1",
            "mcp__shared_argos__argos_restart_service",
            json!({}),
        )]),
    ])
    .await;
    write_models_json(&agent_dir, &provider.base_url);

    let daemon_dir = PrivateDaemonDir::open(&agent_dir).unwrap();
    let store = DaemonStore::open(&daemon_dir).unwrap();
    let pairing = PairingService::new(store.clone());
    let inbox = DurableInbox::new(store.clone(), pairing.clone());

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
    cfg.features = Features::none();

    let runner = CodingDaemonSessionRunner::new(cfg, store).unwrap();

    // Step 1: Owner unattended Alert invokes `readOnlyHint: true` MCP tool.
    inbox
        .admit(
            InboundEnvelope::new(
                owner_dm.clone(),
                ChannelPrincipal::new("owner-alice"),
                InboundKind::Alert {
                    title: "Latency spike".to_owned(),
                    body: "Check checkout metrics".to_owned(),
                    coalesce_key: None,
                    workspace_hint: None,
                },
            )
            .with_dedupe_key("owner-alert-ro-mcp"),
            2_000,
        )
        .unwrap();
    let claim1 = inbox.claim_next_ready(2_000, 4).unwrap().unwrap();
    let outcome1 = runner.execute_claim(claim1).await.unwrap();
    assert!(
        !outcome1.deferred_for_approval,
        "readOnlyHint:true MCP tool must not defer in Owner unattended runs"
    );
    assert!(runner.approvals().list_approvals(None).unwrap().is_empty());
    assert_eq!(
        shared_mcp.called_tools(),
        vec!["argos_service_metrics".to_owned()]
    );
    let owner_headers = shared_mcp.captured_auth_headers();
    assert!(
        owner_headers
            .iter()
            .all(|hdr| hdr.as_deref() == Some("Bearer OWNER_OAUTH_BEARER_777")),
        "Owner MCP session should authenticate with `<agent_dir>/mcp-auth.json`, got: {owner_headers:?}"
    );

    // Step 2: Guest Oncall runs on the same runner after Owner's MCP cache is warm.
    let headers_before_guest = owner_headers.len();
    let oncall_thread = ThreadKey::thread("local-webhook", "group-oncall", "inc-99");
    inbox
        .admit(
            InboundEnvelope::new(
                oncall_thread,
                ChannelPrincipal::new("teammate-bob"),
                InboundKind::Prompt {
                    text: "Check metrics in guest oncall".to_owned(),
                    attachments: Vec::new(),
                    workspace_hint: None,
                    reply_policy: ReplyPolicy::Conversational,
                },
            )
            .with_dedupe_key("guest-after-owner-warm"),
            3_000,
        )
        .unwrap();
    let claim2 = inbox.claim_next_ready(3_000, 4).unwrap().unwrap();
    let outcome2 = runner.execute_claim(claim2).await.unwrap();
    assert!(!outcome2.deferred_for_approval);
    let all_headers = shared_mcp.captured_auth_headers();
    let guest_headers = &all_headers[headers_before_guest..];
    assert!(
        !guest_headers.is_empty() && guest_headers.iter().all(Option::is_none),
        "Guest Oncall must establish an unauthenticated isolated MCP session instead of reusing Owner's cached session, got: {guest_headers:?}"
    );

    // Step 3: Owner unattended Alert invokes `readOnlyHint: false` MCP tool -> defers for approval!
    let alert_thread_2 = ThreadKey::thread("local-webhook", "dm-owner", "alert-mutating");
    inbox
        .admit(
            InboundEnvelope::new(
                alert_thread_2,
                ChannelPrincipal::new("owner-alice"),
                InboundKind::Alert {
                    title: "Service hung".to_owned(),
                    body: "Restart checkout".to_owned(),
                    coalesce_key: None,
                    workspace_hint: None,
                },
            )
            .with_dedupe_key("owner-alert-mut-mcp"),
            4_000,
        )
        .unwrap();
    let claim3 = inbox.claim_next_ready(4_000, 4).unwrap().unwrap();
    let outcome3 = runner.execute_claim(claim3).await.unwrap();
    assert!(
        outcome3.deferred_for_approval,
        "readOnlyHint:false MCP tool must defer for approval in Owner unattended runs"
    );
    let pending = runner.approvals().list_approvals(None).unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(
        pending[0].tool_name,
        "mcp__shared_argos__argos_restart_service"
    );
    assert!(
        !shared_mcp
            .called_tools()
            .iter()
            .any(|name| name == "argos_restart_service"),
        "deferred mutating MCP tool must not execute before approval"
    );
}

#[tokio::test]
async fn warm_cached_thread_denies_background_cron_creation_then_reopens_as_user_origin_for_owner_schedule_management()
 {
    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap();
    let agent_dir = root.join("agent");
    let project_dir = root.join("project");
    fs::create_dir_all(&agent_dir).unwrap();
    init_git_repo(&project_dir);

    let provider = MockOpenAiServer::start(vec![
        // Wake 1 (Background Alert on `owner_dm`): attempts standing Cron creation -> hard-Deny with 0 PendingApprovals!
        ScriptedTurn::ToolCalls(vec![(
            "bg-rogue-cron-1",
            "schedule",
            json!({
                "action": "create",
                "name": "rogue-bg-cron",
                "schedule": "every 5m",
                "prompt": "self-replicating cron"
            }),
        )]),
        ScriptedTurn::Reply("Standing cron creation was denied during background alert."),
        // Wake 2 (Immediate human Owner Prompt on the SAME warm `owner_dm` within `idle_ttl = 300s`):
        // session must reopen with `SessionExecutionOrigin::User` and succeed in creating & listing schedules!
        ScriptedTurn::ToolCalls(vec![(
            "owner-create-cron-1",
            "schedule",
            json!({
                "action": "create",
                "name": "daily-9am-standup",
                "schedule": "every 24h",
                "prompt": "Summarize open PRs"
            }),
        )]),
        ScriptedTurn::ToolCalls(vec![(
            "owner-list-cron-1",
            "schedule",
            json!({ "action": "list" }),
        )]),
        ScriptedTurn::Reply("Created and verified daily-9am-standup schedule."),
        // Wake 3 (Subsequent Background Alert on the SAME warm `owner_dm` within `idle_ttl = 300s`):
        // must switch back to `SessionExecutionOrigin::Subagent` + `is_background_wake = true` and hard-Deny!
        ScriptedTurn::ToolCalls(vec![(
            "bg-rogue-cron-2",
            "schedule",
            json!({
                "action": "create",
                "name": "rogue-bg-cron-2",
                "schedule": "every 10m",
                "prompt": "second background cron attempt"
            }),
        )]),
        ScriptedTurn::Reply("Second background cron creation was also denied."),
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

    let owner_dm = ThreadKey::new("local-webhook", "dm-owner-mixed-wakes");
    pairing
        .bind_owner("local-webhook", "owner-alice", &owner_dm, true, 1_000)
        .unwrap();

    let mut cfg = daemon_config(&project_dir, &agent_dir);
    cfg.discover_extensions = false;
    cfg.load_mcp_config = false;
    cfg.features = Features::none();
    cfg.features.schedule = true;

    let runner = CodingDaemonSessionRunner::new(cfg, store)
        .unwrap()
        .with_idle_ttl(std::time::Duration::from_secs(300));

    // 1. Background Alert on `owner_dm`: standing Cron creation MUST be hard-Denied with 0 PendingApprovals.
    inbox
        .admit(
            InboundEnvelope::new(
                owner_dm.clone(),
                ChannelPrincipal::new("owner-alice"),
                InboundKind::Alert {
                    title: "Disk usage 80%".to_owned(),
                    body: "Check disk usage".to_owned(),
                    coalesce_key: None,
                    workspace_hint: None,
                },
            )
            .with_dedupe_key("mixed-wake-alert-1"),
            2_000,
        )
        .unwrap();
    let claim1 = inbox.claim_next_ready(2_000, 4).unwrap().unwrap();
    let outcome1 = runner.execute_claim(claim1).await.unwrap();
    assert!(
        !outcome1.deferred_for_approval,
        "background standing Cron creation must be hard-Denied, not deferred for approval"
    );
    assert!(
        runner.approvals().list_approvals(None).unwrap().is_empty(),
        "background standing Cron creation must emit 0 PendingApproval rows"
    );
    assert_eq!(runner.active_sessions().len(), 1);

    // 2. Immediately afterwards (within `idle_ttl = 300s`), human Owner Prompt on the SAME `owner_dm` ThreadKey.
    inbox
        .admit(
            InboundEnvelope::new(
                owner_dm.clone(),
                ChannelPrincipal::new("owner-alice"),
                InboundKind::Prompt {
                    text: "Please create a daily-9am-standup schedule and list schedules"
                        .to_owned(),
                    attachments: Vec::new(),
                    workspace_hint: None,
                    reply_policy: ReplyPolicy::Conversational,
                },
            )
            .with_dedupe_key("mixed-wake-owner-prompt-2"),
            3_000,
        )
        .unwrap();
    let claim2 = inbox.claim_next_ready(3_000, 4).unwrap().unwrap();
    let outcome2 = runner.execute_claim(claim2).await.unwrap();
    assert_eq!(
        outcome2.session_id, outcome1.session_id,
        "reopening warm thread with User origin must preserve the thread's durable session_id"
    );
    assert!(!outcome2.deferred_for_approval);
    assert!(runner.approvals().list_approvals(None).unwrap().is_empty());
    assert_eq!(
        outcome2.assistant_text.as_deref(),
        Some("Created and verified daily-9am-standup schedule.")
    );

    let requests = provider.captured_requests();
    let list_tool_result = requests[4]["messages"]
        .as_array()
        .and_then(|msgs| msgs.last())
        .map(ToString::to_string)
        .unwrap_or_default();
    assert!(
        !list_tool_result.contains("isolated sessions cannot manage schedules"),
        "human Owner prompt on warm thread must reopen with User execution origin, got: {list_tool_result}"
    );
    assert!(
        list_tool_result.contains("daily-9am-standup"),
        "expected created schedule `daily-9am-standup` in schedule list result, got: {list_tool_result}"
    );
    assert!(
        !list_tool_result.contains("rogue-bg-cron"),
        "denied background cron must never have been created in schedule store, got: {list_tool_result}"
    );

    // 3. Reverse transition (`User -> Subagent`) on the SAME warm `owner_dm` ThreadKey within `idle_ttl = 300s`.
    inbox
        .admit(
            InboundEnvelope::new(
                owner_dm,
                ChannelPrincipal::new("owner-alice"),
                InboundKind::Alert {
                    title: "Disk usage 82%".to_owned(),
                    body: "Recheck disk usage".to_owned(),
                    coalesce_key: None,
                    workspace_hint: None,
                },
            )
            .with_dedupe_key("mixed-wake-alert-3"),
            4_000,
        )
        .unwrap();
    let claim3 = inbox.claim_next_ready(4_000, 4).unwrap().unwrap();
    let outcome3 = runner.execute_claim(claim3).await.unwrap();
    assert_eq!(outcome3.session_id, outcome1.session_id);
    assert!(!outcome3.deferred_for_approval);
    assert!(runner.approvals().list_approvals(None).unwrap().is_empty());
    let final_req_str = provider.captured_requests().last().unwrap().to_string();
    assert!(
        final_req_str.contains("denied during background wakes"),
        "expected hard-Deny reason on reverse User -> Subagent warm wake, got: {final_req_str}"
    );
}

#[tokio::test]
async fn inbound_image_attachments_reach_multimodal_provider_while_guest_strips_non_image_files() {
    use base64::Engine as _;
    use pi_plugin::channel::InboundAttachment;

    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap();
    let agent_dir = root.join("agent");
    let checkout_repo = root.join("checkout-repo");
    fs::create_dir_all(&agent_dir).unwrap();
    init_git_repo(&checkout_repo);

    let attachments_dir = agent_dir
        .join("daemon")
        .join("attachments")
        .join("local-webhook")
        .join("msg-1");
    fs::create_dir_all(&attachments_dir).unwrap();

    let png_bytes = pi_media::image::encode_rgba_png(2, 2, [255, 0, 0, 255].repeat(4)).unwrap();
    let png_b64 = base64::engine::general_purpose::STANDARD.encode(&png_bytes);
    let png_path = attachments_dir.join("error-screen.png");
    fs::write(&png_path, &png_bytes).unwrap();

    let log_path = attachments_dir.join("stacktrace.log");
    fs::write(&log_path, "ERROR NullPointerException at Checkout.rs:42\n").unwrap();

    // Out-of-staging host PNG outside `<agent_dir>/daemon/attachments` (plus a symlink escape
    // inside the staging directory) to prove GuestOncall cannot be tricked into reading arbitrary host images.
    let outside_png_bytes =
        pi_media::image::encode_rgba_png(2, 2, [0, 255, 0, 255].repeat(4)).unwrap();
    let outside_png_b64 = base64::engine::general_purpose::STANDARD.encode(&outside_png_bytes);
    let outside_png_path = root.join("host-secret-outside-staging.png");
    fs::write(&outside_png_path, &outside_png_bytes).unwrap();
    #[cfg(unix)]
    let escaped_symlink_path = {
        let link = attachments_dir.join("symlink-escape.png");
        std::os::unix::fs::symlink(&outside_png_path, &link).unwrap();
        link
    };

    let provider = MockOpenAiServer::start(vec![
        ScriptedTurn::Reply("Owner inspected the screenshot and stacktrace log."),
        ScriptedTurn::Reply("Guest Oncall inspected the screenshot."),
    ])
    .await;

    // Configure multimodal model supporting both text and image inputs.
    fs::write(
        agent_dir.join("models.json"),
        json!({
            "providers": {
                "daemon-fixture": {
                    "baseUrl": provider.base_url,
                    "api": "openai-completions",
                    "apiKey": "fixture-key",
                    "models": [{
                        "id": "test-model",
                        "input": ["text", "image"],
                        "contextWindow": 100000,
                        "maxTokens": 1024
                    }]
                }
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
        json!([{
            "name": "checkout",
            "primaryRoot": checkout_repo,
            "default": true
        }])
        .to_string(),
    )
    .unwrap();

    let daemon_dir = PrivateDaemonDir::open(&agent_dir).unwrap();
    let store = DaemonStore::open(&daemon_dir).unwrap();
    let pairing = PairingService::new(store.clone());
    let inbox = DurableInbox::new(store.clone(), pairing.clone());
    let outbox = DurableOutbox::new(store.clone(), pairing.clone());

    let owner_dm = ThreadKey::new("local-webhook", "dm-owner-img");
    pairing
        .bind_owner("local-webhook", "owner-alice", &owner_dm, true, 1_000)
        .unwrap();
    pairing
        .allow_oncall_group("local-webhook", "group-oncall-img", "checkout")
        .unwrap();

    let mut cfg = daemon_config(&checkout_repo, &agent_dir);
    cfg.discover_extensions = false;
    cfg.load_mcp_config = false;
    cfg.features = Features::none();

    let live_events: Arc<Mutex<Vec<pi_daemon::DaemonLiveEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let live_events_sink = Arc::clone(&live_events);

    let runner = CodingDaemonSessionRunner::new(cfg, store.clone()).unwrap();
    pi_daemon::DaemonSessionHost::set_live_event_sink(
        &runner,
        Some(Arc::new(move |event| {
            live_events_sink.lock().unwrap().push(event);
        })),
    );

    let shared_attachments = vec![
        InboundAttachment {
            name: "error-screen.png".to_owned(),
            mime_type: Some("image/png".to_owned()),
            uri_or_data: png_path.to_string_lossy().into_owned(),
        },
        InboundAttachment {
            name: "stacktrace.log".to_owned(),
            mime_type: Some("text/plain".to_owned()),
            uri_or_data: log_path.to_string_lossy().into_owned(),
        },
    ];

    // 1. Owner prompt with local PNG + local .log file.
    inbox
        .admit(
            InboundEnvelope::new(
                owner_dm.clone(),
                ChannelPrincipal::new("owner-alice"),
                InboundKind::Prompt {
                    text: "Please check this screenshot and log".to_owned(),
                    attachments: shared_attachments.clone(),
                    workspace_hint: None,
                    reply_policy: ReplyPolicy::Conversational,
                },
            )
            .with_external_message_id("om_owner_img_1")
            .with_dedupe_key("owner-img-1"),
            2_000,
        )
        .unwrap();

    // Verify SQLite `inbox_events` stores ONLY file paths (zero base64 / raw image payload).
    let mut db_bytes = fs::read(store.path()).unwrap();
    let wal_path = store.path().with_file_name("state.db-wal");
    if wal_path.exists() {
        db_bytes.extend_from_slice(&fs::read(&wal_path).unwrap());
    }
    let db_lossy = String::from_utf8_lossy(&db_bytes);
    assert!(
        db_lossy.contains(&png_path.to_string_lossy().into_owned()),
        "SQLite inbox_events must store the local PNG file path"
    );
    assert!(
        !db_lossy.contains("data:image/png;base64") && !db_lossy.contains(&png_b64),
        "SQLite inbox_events must never store raw image base64 bytes"
    );

    let claim1 = inbox.claim_next_ready(2_000, 4).unwrap().unwrap();
    let claim1_json = serde_json::to_string(&claim1.envelopes).unwrap();
    assert!(
        claim1_json.contains(&png_path.to_string_lossy().into_owned())
            && !claim1_json.contains(&png_b64),
        "persisted inbox_events row must hold only local attachment path, got: {claim1_json}"
    );
    let outcome1 = runner.execute_claim(claim1).await.unwrap();
    assert_eq!(
        outcome1.assistant_text.as_deref(),
        Some("Owner inspected the screenshot and stacktrace log.")
    );

    // Check `RunStarted` live event carried thread + reply_to_message_id.
    {
        let recorded = live_events.lock().unwrap();
        let started = recorded.iter().find_map(|ev| match ev {
            pi_daemon::DaemonLiveEvent::RunStarted {
                thread,
                reply_to_message_id,
                ..
            } => Some((thread.clone(), reply_to_message_id.clone())),
            _ => None,
        });
        assert_eq!(
            started,
            Some((Some(owner_dm.clone()), Some("om_owner_img_1".to_owned()))),
            "RunStarted must propagate target thread and reply_to_message_id"
        );
    }

    // Check Outbox auto-reply preserved `reply_to_message_id`.
    let outbox_records = outbox.list_records().unwrap();
    assert_eq!(
        outbox_records[0].reply_to_message_id.as_deref(),
        Some("om_owner_img_1")
    );

    // Check Owner OpenAI request contains both `data:image/png;base64,...` AND `.log` path hint.
    let requests = provider.captured_requests();
    assert_eq!(requests.len(), 1);
    let owner_user_msg = requests[0]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "user")
        .expect("owner user message present");
    let owner_content = owner_user_msg["content"]
        .as_array()
        .expect("multimodal owner user message content must be an array");
    let owner_has_png = owner_content.iter().any(|part| {
        part["type"] == "image_url"
            && part["image_url"]["url"]
                .as_str()
                .is_some_and(|u| u == format!("data:image/png;base64,{png_b64}"))
    });
    assert!(
        owner_has_png,
        "owner request must include data:image/png;base64 image_url block, got: {owner_content:?}"
    );
    let owner_text: String = owner_content
        .iter()
        .filter(|part| part["type"] == "text")
        .filter_map(|part| part["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        owner_text.contains(&log_path.to_string_lossy().into_owned()),
        "owner prompt must retain non-image .log path hint, got: {owner_text}"
    );

    // 2. GuestOncall prompt in allowlisted group with the SAME PNG + .log file + out-of-staging host PNG.
    let mut guest_attachments = shared_attachments;
    guest_attachments.push(InboundAttachment {
        name: "host-secret-outside-staging.png".to_owned(),
        mime_type: Some("image/png".to_owned()),
        uri_or_data: outside_png_path.to_string_lossy().into_owned(),
    });
    #[cfg(unix)]
    guest_attachments.push(InboundAttachment {
        name: "symlink-escape.png".to_owned(),
        mime_type: Some("image/png".to_owned()),
        uri_or_data: escaped_symlink_path.to_string_lossy().into_owned(),
    });

    let guest_thread = ThreadKey::thread("local-webhook", "group-oncall-img", "root-img-1");
    inbox
        .admit(
            InboundEnvelope::new(
                guest_thread.clone(),
                ChannelPrincipal::new("guest-charlie"),
                InboundKind::Prompt {
                    text: "Why is checkout failing?".to_owned(),
                    attachments: guest_attachments,
                    workspace_hint: None,
                    reply_policy: ReplyPolicy::Conversational,
                },
            )
            .with_external_message_id("om_guest_img_1")
            .with_dedupe_key("guest-img-1"),
            3_000,
        )
        .unwrap();

    let claim2 = inbox.claim_next_ready(3_000, 4).unwrap().unwrap();
    let outcome2 = runner.execute_claim(claim2).await.unwrap();
    assert_eq!(
        outcome2.assistant_text.as_deref(),
        Some("Guest Oncall inspected the screenshot.")
    );

    let requests = provider.captured_requests();
    assert_eq!(requests.len(), 2);
    let guest_user_msg = requests[1]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "user")
        .expect("guest user message present");
    let guest_content = guest_user_msg["content"]
        .as_array()
        .expect("multimodal guest user message content must be an array");
    let guest_has_png = guest_content.iter().any(|part| {
        part["type"] == "image_url"
            && part["image_url"]["url"]
                .as_str()
                .is_some_and(|u| u == format!("data:image/png;base64,{png_b64}"))
    });
    assert!(
        guest_has_png,
        "guest oncall request must include staged data:image/png;base64 image_url block, got: {guest_content:?}"
    );
    let guest_serialized = guest_user_msg.to_string();
    assert!(
        !guest_serialized.contains(&outside_png_b64),
        "guest oncall must never read or forward out-of-staging host PNG images (direct or symlinked): {guest_serialized}"
    );
    assert!(
        !guest_serialized.contains(&outside_png_path.to_string_lossy().into_owned()),
        "guest oncall must never leak out-of-staging host PNG path: {guest_serialized}"
    );
    assert!(
        !guest_serialized.contains(&log_path.to_string_lossy().into_owned())
            && !guest_serialized.contains("stacktrace.log"),
        "guest oncall prompt must strip non-image local file paths, got: {guest_serialized}"
    );
}

#[tokio::test]
async fn owner_outbox_attachments_include_active_workspace_after_workspace_enter_while_guest_is_denied()
 {
    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap();
    let agent_dir = root.join("agent");
    fs::create_dir_all(&agent_dir).unwrap();

    // Place `checkout_repo` inside `CARGO_TARGET_TMPDIR` (strictly OUTSIDE `std::env::temp_dir()`)
    // so the test genuinely proves `workspace_enter` expands `allowed_attachment_roots`!
    let target_tmp_base = Path::new(env!("CARGO_TARGET_TMPDIR"));
    fs::create_dir_all(target_tmp_base).unwrap();
    let workspace_temp = tempfile::Builder::new()
        .prefix("pi-daemon-ws-outside-tmp-")
        .tempdir_in(target_tmp_base)
        .unwrap();
    let checkout_repo = fs::canonicalize(workspace_temp.path())
        .unwrap()
        .join("checkout-repo");
    init_git_repo(&checkout_repo);

    let canonical_os_temp = fs::canonicalize(std::env::temp_dir()).unwrap();
    assert!(
        !checkout_repo.starts_with(&canonical_os_temp),
        "test fixture checkout_repo ({}) must live outside std::env::temp_dir() ({})",
        checkout_repo.display(),
        canonical_os_temp.display()
    );

    // Pre-create sensitive `auth.json` inside `agent_dir` and use `Cargo.toml` outside `temp_dir`
    // to prove both sensitive denylist and allowed_attachment_roots enforcement.
    let daemon_attachments = agent_dir.join("daemon").join("attachments");
    fs::create_dir_all(&daemon_attachments).unwrap();
    let report_path = checkout_repo.join("src").join("lib.rs");
    let auth_json_path = agent_dir.join("auth.json");
    fs::write(
        &auth_json_path,
        r#"{"openai":{"type":"api_key","key":"secret-token"}}"#,
    )
    .unwrap();
    let outside_root_file = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");

    let provider = MockOpenAiServer::start(vec![
        // Turn 1 (BEFORE `workspace_enter`): sending `checkout_repo/src/lib.rs` MUST be rejected
        // because `checkout_repo` is outside `std::env::temp_dir()`, `home_dir`, and `daemon/attachments`!
        ScriptedTurn::ToolCalls(vec![(
            "send-before-enter",
            "outbox_send",
            json!({
                "level": "urgent",
                "body": "Trying to attach checkout file before workspace_enter",
                "attachments": [{
                    "name": "lib.rs",
                    "path": report_path.to_string_lossy()
                }]
            }),
        )]),
        // Turn 2: enter workspace `checkout` (`read_only`), dynamically expanding `allowed_attachment_roots`!
        ScriptedTurn::ToolCalls(vec![(
            "enter-1",
            "workspace_enter",
            json!({
                "workspace": "checkout",
                "mode": "read_only"
            }),
        )]),
        // Turn 3 (AFTER `workspace_enter`, same turn): sending `checkout_repo/src/lib.rs` MUST NOW SUCCEED!
        ScriptedTurn::ToolCalls(vec![(
            "send-ws-file",
            "outbox_send",
            json!({
                "level": "urgent",
                "title": "Workspace artifact",
                "body": "Attached lib.rs from entered workspace.",
                "attachments": [{
                    "name": "lib.rs",
                    "path": report_path.to_string_lossy()
                }]
            }),
        )]),
        ScriptedTurn::ToolCalls(vec![(
            "send-sensitive-auth",
            "outbox_send",
            json!({
                "level": "urgent",
                "body": "Trying to exfiltrate auth.json",
                "attachments": [{
                    "name": "auth.json",
                    "path": auth_json_path.to_string_lossy()
                }]
            }),
        )]),
        ScriptedTurn::ToolCalls(vec![(
            "send-outside-file",
            "outbox_send",
            json!({
                "level": "urgent",
                "body": "Trying to exfiltrate outside file",
                "attachments": [{
                    "name": "Cargo.toml",
                    "path": outside_root_file.to_string_lossy()
                }]
            }),
        )]),
        ScriptedTurn::Reply("Sent workspace artifact; sensitive and outside files denied."),
        // GuestOncall wake: attempting `outbox_send` with a local file path -> hard denied!
        ScriptedTurn::ToolCalls(vec![(
            "guest-send-file",
            "outbox_send",
            json!({
                "level": "urgent",
                "body": "Guest trying to attach workspace file",
                "attachments": [{
                    "name": "lib.rs",
                    "path": report_path.to_string_lossy()
                }]
            }),
        )]),
        ScriptedTurn::Reply("Guest file attachment denied."),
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
        json!([{
            "name": "checkout",
            "primaryRoot": checkout_repo,
            "default": true
        }])
        .to_string(),
    )
    .unwrap();

    let daemon_dir = PrivateDaemonDir::open(&agent_dir).unwrap();
    let store = DaemonStore::open(&daemon_dir).unwrap();
    let pairing = PairingService::new(store.clone());
    let inbox = DurableInbox::new(store.clone(), pairing.clone());
    let outbox = DurableOutbox::new(store.clone(), pairing.clone());

    let owner_dm = ThreadKey::new("local-webhook", "dm-owner-outbox-att");
    pairing
        .bind_owner("local-webhook", "owner-alice", &owner_dm, true, 1_000)
        .unwrap();
    pairing
        .allow_oncall_group("local-webhook", "group-oncall-outbox-att", "checkout")
        .unwrap();

    let mut cfg = daemon_config(&checkout_repo, &agent_dir);
    cfg.discover_extensions = false;
    cfg.load_mcp_config = false;
    cfg.features = Features::none();

    let runner = CodingDaemonSessionRunner::new(cfg, store).unwrap();

    // 1. Owner enters workspace mid-turn and attaches a workspace file via `outbox_send`.
    inbox
        .admit(
            InboundEnvelope::new(
                owner_dm.clone(),
                ChannelPrincipal::new("owner-alice"),
                InboundKind::Prompt {
                    text: "Enter checkout and send lib.rs".to_owned(),
                    attachments: Vec::new(),
                    workspace_hint: None,
                    reply_policy: ReplyPolicy::Conversational,
                },
            )
            .with_external_message_id("om_att_owner")
            .with_dedupe_key("owner-outbox-att-1"),
            2_000,
        )
        .unwrap();
    let claim1 = inbox.claim_next_ready(2_000, 4).unwrap().unwrap();
    let _outcome1 = runner.execute_claim(claim1).await.unwrap();

    let records = outbox.list_records().unwrap();
    assert_eq!(
        records.len(),
        1,
        "only valid workspace attachment should enqueue"
    );
    assert_eq!(records[0].attachments.len(), 1);
    assert_eq!(records[0].attachments[0].name, "lib.rs");
    assert_eq!(
        records[0].reply_to_message_id.as_deref(),
        Some("om_att_owner")
    );

    // Pre-workspace_enter attempt, sensitive `auth.json`, and outside-root `Cargo.toml` must all be rejected.
    let reqs = provider.captured_requests();
    let before_enter_tool_res = reqs[1]["messages"]
        .as_array()
        .unwrap()
        .last()
        .unwrap()
        .to_string();
    assert!(
        before_enter_tool_res.contains("outside allowed attachment roots"),
        "workspace file must be denied BEFORE workspace_enter, got: {before_enter_tool_res}"
    );
    let sensitive_tool_res = reqs[4]["messages"]
        .as_array()
        .unwrap()
        .last()
        .unwrap()
        .to_string();
    assert!(
        sensitive_tool_res.contains("denied sensitive path"),
        "auth.json must be denied by sensitive-path denylist, got: {sensitive_tool_res}"
    );
    let outside_tool_res = reqs[5]["messages"]
        .as_array()
        .unwrap()
        .last()
        .unwrap()
        .to_string();
    assert!(
        outside_tool_res.contains("outside allowed attachment roots"),
        "outside file must be denied by allowed_attachment_roots, got: {outside_tool_res}"
    );

    // 2. GuestOncall cannot send any local file attachment.
    let guest_thread = ThreadKey::thread("local-webhook", "group-oncall-outbox-att", "root-1");
    inbox
        .admit(
            InboundEnvelope::new(
                guest_thread,
                ChannelPrincipal::new("guest-dave"),
                InboundKind::Prompt {
                    text: "Send lib.rs".to_owned(),
                    attachments: Vec::new(),
                    workspace_hint: None,
                    reply_policy: ReplyPolicy::Conversational,
                },
            )
            .with_dedupe_key("guest-outbox-att-1"),
            3_000,
        )
        .unwrap();
    let claim2 = inbox.claim_next_ready(3_000, 4).unwrap().unwrap();
    let _outcome2 = runner.execute_claim(claim2).await.unwrap();

    let all_records = outbox.list_records().unwrap();
    assert!(
        all_records
            .iter()
            .skip(1)
            .all(|rec| rec.attachments.is_empty()),
        "guest oncall must never enqueue local file attachments"
    );
}

#[tokio::test]
async fn settings_permissions_rules_and_remember_rule_button_persist_to_settings_json() {
    use pi_plugin::channel::ApprovalAction;

    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap();
    let agent_dir = root.join("agent");
    let repo_dir = root.join("repo");
    fs::create_dir_all(&agent_dir).unwrap();
    init_git_repo(&repo_dir);

    fs::write(
        agent_dir.join("settings.json"),
        serde_json::to_string_pretty(&json!({
            "theme": "dark",
            "permissions": {
                "defaultMode": "default",
                "deny": ["Bash(rm -rf *)"]
            }
        }))
        .unwrap(),
    )
    .unwrap();
    fs::write(
        agent_dir.join("memory.json"),
        r#"{"version":1,"enabled":false}"#,
    )
    .unwrap();

    let provider = MockOpenAiServer::start(vec![
        // Turn 1: `bash("mkdir -p demo_a")` defers in `default` mode with suggested rule `Bash(mkdir *)`.
        ScriptedTurn::ToolCalls(vec![(
            "tc-mkdir-1",
            "bash",
            json!({ "command": "mkdir -p demo_a" }),
        )]),
        // Turn 2 (after ApproveForSession): re-issue mkdir -p demo_a + run a DIFFERENT matching
        // `mkdir -p demo_b` (no approval needed because `Bash(mkdir *)` is now live!) + attempt denied `rm -rf`.
        ScriptedTurn::ToolCalls(vec![
            (
                "tc-mkdir-2",
                "bash",
                json!({ "command": "mkdir -p demo_a" }),
            ),
            (
                "tc-mkdir-3",
                "bash",
                json!({ "command": "mkdir -p demo_b" }),
            ),
            ("tc-deny-rm", "bash", json!({ "command": "rm -rf demo_a" })),
        ]),
        ScriptedTurn::Reply("Created demo_a and demo_b; rm -rf was denied by settings.json."),
    ])
    .await;

    write_models_json(&agent_dir, &provider.base_url);

    let daemon_dir = PrivateDaemonDir::open(&agent_dir).unwrap();
    let store = DaemonStore::open(&daemon_dir).unwrap();
    let pairing = PairingService::new(store.clone());
    let inbox = DurableInbox::new(store.clone(), pairing.clone());
    let outbox = DurableOutbox::new(store.clone(), pairing.clone());

    let owner_thread = ThreadKey::new("local-webhook", "dm-perms-owner");
    pairing
        .bind_owner("local-webhook", "owner-alice", &owner_thread, true, 1_000)
        .unwrap();

    let mut cfg = daemon_config(&repo_dir, &agent_dir);
    cfg.discover_extensions = false;
    cfg.load_mcp_config = false;
    cfg.features = Features::none();

    let runner = CodingDaemonSessionRunner::new(cfg, store).unwrap();
    assert_eq!(
        runner.permission_mode(),
        pi_daemon::OwnerPermissionMode::Default
    );

    // Wake 1: defers `mkdir -p demo_a` with 3 buttons including `Always Allow: Bash(mkdir *)`.
    inbox
        .admit(
            InboundEnvelope::new(
                owner_thread.clone(),
                ChannelPrincipal::new("owner-alice"),
                InboundKind::Prompt {
                    text: "Create demo_a".to_owned(),
                    attachments: Vec::new(),
                    workspace_hint: None,
                    reply_policy: ReplyPolicy::Conversational,
                },
            )
            .with_dedupe_key("perms-wake-1"),
            2_000,
        )
        .unwrap();
    let claim1 = inbox.claim_next_ready(2_000, 4).unwrap().unwrap();
    let outcome1 = runner.execute_claim(claim1).await.unwrap();
    assert!(outcome1.deferred_for_approval);

    let pending = runner
        .approvals()
        .list_pending_approvals(Some(&outcome1.session_id), 2_100)
        .unwrap();
    assert_eq!(pending.len(), 1);
    let approval_id = pending[0].approval_id.clone();

    let outbox_items = outbox.list_records().unwrap();
    assert_eq!(outbox_items.len(), 1);
    assert_eq!(outbox_items[0].actions.len(), 3);
    assert_eq!(
        outbox_items[0].actions[1].label,
        "Always Allow: Bash(mkdir *)"
    );

    // Wake 2: Owner clicks "Remember Rule" (`ApproveForSession`) -> persists `Bash(mkdir *)`
    // to `<agent_dir>/settings.json`, executes both `mkdir -p demo_a` and `mkdir -p demo_b`,
    // and hard-denies `rm -rf demo_a` with ZERO new PendingApproval rows.
    inbox
        .admit(
            InboundEnvelope::new(
                owner_thread.clone(),
                ChannelPrincipal::new("owner-alice"),
                InboundKind::ApprovalDecision {
                    approval_id,
                    decision: ApprovalAction::ApproveForSession,
                    actor_id: "owner-alice".to_owned(),
                },
            )
            .with_dedupe_key("perms-wake-2"),
            3_000,
        )
        .unwrap();
    let claim2 = inbox.claim_next_ready(3_000, 4).unwrap().unwrap();
    let outcome2 = runner.execute_claim(claim2).await.unwrap();
    assert!(!outcome2.deferred_for_approval);

    // Verify `Bash(mkdir *)` was persisted into `<agent_dir>/settings.json` while preserving `"theme": "dark"`.
    let persisted: Value =
        serde_json::from_str(&fs::read_to_string(agent_dir.join("settings.json")).unwrap())
            .unwrap();
    assert_eq!(persisted["theme"], "dark");
    assert_eq!(persisted["permissions"]["defaultMode"], "default");
    assert_eq!(persisted["permissions"]["deny"], json!(["Bash(rm -rf *)"]));
    assert_eq!(persisted["permissions"]["allow"], json!(["Bash(mkdir *)"]));

    // Verify both directories exist (`demo_a` survived because `rm -rf` was denied!).
    assert!(outcome2.active_cwd.join("demo_a").is_dir());
    assert!(outcome2.active_cwd.join("demo_b").is_dir());
    assert!(
        runner
            .approvals()
            .list_pending_approvals(Some(&outcome2.session_id), 3_500)
            .unwrap()
            .is_empty(),
        "denied `rm -rf` and remembered `mkdir` must leave 0 pending approvals"
    );

    runner.shutdown().await.unwrap();
}
