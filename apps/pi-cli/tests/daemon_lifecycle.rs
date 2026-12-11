//! End-to-end CLI daemon lifecycle tests across real `pi` subprocesses, loopback HTTP webhook
//! ingress, `daemon.sock` NDJSON IPC, 0-token deferred permissions, `pi approve`, and `idle_ttl` eviction.

use std::collections::VecDeque;
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::response::IntoResponse;
use pi_daemon::DaemonIpcClient;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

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
                                .expect("unexpected extra LLM request in scripted daemon CLI test")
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

    fn captured_request_count(&self) -> usize {
        self.state.lock().unwrap().captured_requests.len()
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
        "id": "cli-daemon-test",
        "object": "chat.completion.chunk",
        "model": "test-model",
        "choices": [{ "index": 0, "delta": delta, "finish_reason": null }]
    });
    let end = json!({
        "id": "cli-daemon-test",
        "object": "chat.completion.chunk",
        "model": "test-model",
        "choices": [{ "index": 0, "delta": {}, "finish_reason": finish_reason }]
    });
    (
        [("content-type", "text/event-stream")],
        format!("data: {chunk}\n\ndata: {end}\n\ndata: [DONE]\n\n"),
    )
}

fn run_pi_cli(cwd: &Path, agent_dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_pi"))
        .arg("--cwd")
        .arg(cwd)
        .arg("--agent-dir")
        .arg(agent_dir)
        .args(args)
        .output()
        .expect("run pi binary")
}

struct DaemonCleanupGuard {
    cwd: PathBuf,
    agent_dir: PathBuf,
    pid: Option<u32>,
}

impl Drop for DaemonCleanupGuard {
    fn drop(&mut self) {
        let _ = run_pi_cli(&self.cwd, &self.agent_dir, &["daemon", "stop"]);
        #[cfg(unix)]
        if let Some(pid) = self.pid {
            let _ = Command::new("kill")
                .args(["-TERM", &pid.to_string()])
                .output();
        }
    }
}

async fn post_webhook_json(
    addr: SocketAddr,
    path: &str,
    bearer: &str,
    body: &Value,
) -> (u16, String) {
    let payload = serde_json::to_vec(body).unwrap();
    let req = format!(
        "POST {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nAuthorization: Bearer {bearer}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        payload.len()
    );
    let mut stream = TcpStream::connect(addr).await.expect("connect webhook");
    stream.write_all(req.as_bytes()).await.unwrap();
    stream.write_all(&payload).await.unwrap();
    stream.flush().await.unwrap();

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.unwrap();
    let text = String::from_utf8_lossy(&raw);
    let (head, resp_body) = text.split_once("\r\n\r\n").expect("HTTP response split");
    let code: u16 = head
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    (code, resp_body.to_owned())
}

#[tokio::test]
async fn cli_daemon_end_to_end_webhook_wake_defer_cli_approve_and_idle_eviction() {
    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap();
    let agent_dir = root.join("agent");
    let project_dir = root.join("project");
    fs::create_dir_all(&agent_dir).unwrap();
    fs::create_dir_all(&project_dir).unwrap();

    let provider = MockOpenAiServer::start(vec![
        // 1. Webhook triggers run -> attempts unallowlisted `bash("sh deploy.sh")` -> deferred at 0 extra LLM turns!
        ScriptedTurn::ToolCalls(vec![(
            "cli-bash-defer",
            "bash",
            json!({
                "command": "sh deploy.sh"
            }),
        )]),
        // 2. `pi approve <id>` wakes the session -> consumes one-time ApprovalGrant and executes `sh deploy.sh`.
        ScriptedTurn::ToolCalls(vec![(
            "cli-bash-approved",
            "bash",
            json!({
                "command": "sh deploy.sh"
            }),
        )]),
        ScriptedTurn::Reply("Deployment finished cleanly after CLI approval."),
    ])
    .await;

    fs::write(
        agent_dir.join("models.json"),
        json!({
            "providers": {
                "daemon-cli-fixture": {
                    "baseUrl": provider.base_url,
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
    fs::write(
        agent_dir.join("settings.json"),
        json!({
            "defaultProvider": "daemon-cli-fixture",
            "defaultModel": "test-model"
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        agent_dir.join("memory.json"),
        r#"{"version":1,"enabled":false}"#,
    )
    .unwrap();

    let mut cleanup = DaemonCleanupGuard {
        cwd: project_dir.clone(),
        agent_dir: agent_dir.clone(),
        pid: None,
    };

    // 1. Start detached background daemon with `idle_ttl = 100ms` and built-in loopback webhook channel.
    let start_out = run_pi_cli(
        &project_dir,
        &agent_dir,
        &[
            "--offline",
            "--no-extensions",
            "--no-mcp",
            "daemon",
            "start",
            "--webhook-addr",
            "127.0.0.1:0",
            "--webhook-secret",
            "e2e-webhook-secret",
            "--idle-ttl-ms",
            "100",
            "--permission-mode",
            "default",
            "--json",
        ],
    );
    assert!(
        start_out.status.success(),
        "pi daemon start failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&start_out.stdout),
        String::from_utf8_lossy(&start_out.stderr),
    );
    let start_json: Value = serde_json::from_slice(&start_out.stdout).expect("parse start JSON");
    assert_eq!(start_json["permissionMode"], "default");
    cleanup.pid = start_json["pid"].as_u64().map(|p| p as u32);
    let webhook_addr: SocketAddr = start_json["webhookListenAddr"]
        .as_str()
        .expect("webhookListenAddr in status JSON")
        .parse()
        .expect("parse webhook SocketAddr");

    let daemon_home = agent_dir.join("daemon").join("home");
    fs::create_dir_all(&daemon_home).unwrap();
    let marker_path = daemon_home.join("deployed.marker");
    fs::write(
        daemon_home.join("deploy.sh"),
        "#!/bin/sh\necho ok > deployed.marker\n",
    )
    .unwrap();

    // 2. POST webhook prompt -> hits deferred `bash` -> stops immediately at 1 LLM request (0 extra tokens!).
    let (http_code, http_body) = post_webhook_json(
        webhook_addr,
        "/v1/inbox/ops-channel",
        "e2e-webhook-secret",
        &json!({
            "text": "Run deploy.sh now",
            "dedupeKey": "e2e-deploy-1"
        }),
    )
    .await;
    assert_eq!(http_code, 202, "unexpected webhook response: {http_body}");

    let ipc_client = DaemonIpcClient::for_agent_dir(&agent_dir);
    let deadline = Instant::now() + Duration::from_secs(10);
    let approval_id = loop {
        let status = ipc_client.status().await.expect("poll daemon status");
        if status.pending_approvals == 1 && status.inbox.claimed == 0 && status.inbox.pending == 0 {
            break status.pending_approval_ids[0].clone();
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for deferred approval; latest status: {status:?}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    };

    assert_eq!(
        provider.captured_request_count(),
        1,
        "deferred bash tool call must stop immediately at 0 extra LLM turns"
    );
    assert!(
        !marker_path.exists(),
        "deploy.sh must NOT execute before owner approval"
    );

    // 3. Run `pi approve <approval-id>` over CLI -> wakes sleeping/evicted session, consumes 1-time grant, completes!
    let approve_out = run_pi_cli(
        &project_dir,
        &agent_dir,
        &["approve", &approval_id, "--json"],
    );
    assert!(
        approve_out.status.success(),
        "pi approve failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&approve_out.stdout),
        String::from_utf8_lossy(&approve_out.stderr),
    );

    let resume_deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let status = ipc_client
            .status()
            .await
            .expect("poll daemon status after approve");
        if marker_path.is_file()
            && status.pending_approvals == 0
            && status.inbox.claimed == 0
            && status.inbox.pending == 0
        {
            break;
        }
        assert!(
            Instant::now() < resume_deadline,
            "timed out waiting for approved session completion; latest status: {status:?}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(provider.captured_request_count(), 3);

    // 4. Wait 150ms (> `idle_ttl = 100ms`) and verify `active_in_memory_sessions == 0`!
    tokio::time::sleep(Duration::from_millis(150)).await;
    let eviction_deadline = Instant::now() + Duration::from_millis(500);
    loop {
        let status_out = run_pi_cli(&project_dir, &agent_dir, &["daemon", "status", "--json"]);
        assert!(status_out.status.success());
        let status_json: Value = serde_json::from_slice(&status_out.stdout).unwrap();
        if status_json["activeInMemorySessions"].as_u64() == Some(0) {
            break;
        }
        assert!(
            Instant::now() < eviction_deadline,
            "expected active_in_memory_sessions == 0 after 150ms idle_ttl eviction, got: {status_json}"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    // 5. Clean shutdown via `pi daemon stop`.
    let stop_out = run_pi_cli(&project_dir, &agent_dir, &["daemon", "stop"]);
    assert!(
        stop_out.status.success(),
        "pi daemon stop failed: {}",
        String::from_utf8_lossy(&stop_out.stderr)
    );
    cleanup.pid = None;
}

#[test]
fn cli_daemon_start_rejects_home_and_symlink_paths_without_creating_logs_and_hardens_daemon_log_0600()
 {
    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap();
    let project_dir = root.join("project");
    fs::create_dir_all(&project_dir).unwrap();

    // 1. `--agent-dir "$HOME" daemon start` must fail before creating `$HOME/logs` or `$HOME/daemon`.
    let fake_home = root.join("fake-home");
    fs::create_dir_all(&fake_home).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&fake_home, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let home_out = Command::new(env!("CARGO_BIN_EXE_pi"))
        .env("HOME", &fake_home)
        .arg("--cwd")
        .arg(&project_dir)
        .arg("--agent-dir")
        .arg(&fake_home)
        .args([
            "--offline",
            "--no-extensions",
            "--no-mcp",
            "daemon",
            "start",
        ])
        .output()
        .expect("run pi daemon start against $HOME");
    assert!(
        !home_out.status.success(),
        "expected pi daemon start on $HOME to be rejected"
    );
    assert!(
        !fake_home.join("logs").exists(),
        "pi daemon start must not create $HOME/logs before rejecting $HOME"
    );
    assert!(
        !fake_home.join("daemon").exists(),
        "pi daemon start must not create $HOME/daemon before rejecting $HOME"
    );

    // 2. Nonexistent `agent_dir` under a symlinked parent directory (and direct symlinked `agent_dir`)
    // must be rejected without creating directories or log files through the symlink.
    #[cfg(unix)]
    {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let real_parent = root.join("real-parent");
        fs::create_dir_all(&real_parent).unwrap();
        fs::set_permissions(&real_parent, fs::Permissions::from_mode(0o700)).unwrap();

        let symlink_parent = root.join("symlink-parent");
        symlink(&real_parent, &symlink_parent).unwrap();

        let nested_under_symlink = symlink_parent.join("nested-agent");
        let symlink_parent_out = run_pi_cli(
            &project_dir,
            &nested_under_symlink,
            &[
                "--offline",
                "--no-extensions",
                "--no-mcp",
                "daemon",
                "start",
            ],
        );
        assert!(
            !symlink_parent_out.status.success(),
            "expected agent_dir under symlinked parent to be rejected"
        );
        assert!(
            !real_parent.join("nested-agent").exists(),
            "pi daemon start must not create agent_dir through symlinked ancestor"
        );
        assert!(
            !real_parent.join("logs").exists(),
            "pi daemon start must not create logs dir through symlinked ancestor"
        );

        let direct_symlink_agent = root.join("direct-symlink-agent");
        symlink(&real_parent, &direct_symlink_agent).unwrap();
        let direct_symlink_out = run_pi_cli(
            &project_dir,
            &direct_symlink_agent,
            &[
                "--offline",
                "--no-extensions",
                "--no-mcp",
                "daemon",
                "start",
            ],
        );
        assert!(
            !direct_symlink_out.status.success(),
            "expected symlinked agent_dir to be rejected"
        );
        assert!(
            !real_parent.join("daemon").exists() && !real_parent.join("logs").exists(),
            "pi daemon start must not create daemon/ or logs/ inside symlink target"
        );

        // 3. Pre-existing `0644` `<agent_dir>/daemon/daemon.log` must be hardened to `0600`
        // (preserving existing contents in append mode) on `pi daemon start`.
        let valid_agent = root.join("valid-agent");
        let daemon_subdir = valid_agent.join("daemon");
        fs::create_dir_all(&daemon_subdir).unwrap();
        fs::set_permissions(&valid_agent, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(&daemon_subdir, fs::Permissions::from_mode(0o700)).unwrap();

        let pre_existing_log = daemon_subdir.join("daemon.log");
        fs::write(&pre_existing_log, b"pre-existing log entry\n").unwrap();
        fs::set_permissions(&pre_existing_log, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            fs::metadata(&pre_existing_log)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o644
        );

        let mut cleanup = DaemonCleanupGuard {
            cwd: project_dir.clone(),
            agent_dir: valid_agent.clone(),
            pid: None,
        };
        let start_out = run_pi_cli(
            &project_dir,
            &valid_agent,
            &[
                "--offline",
                "--no-extensions",
                "--no-mcp",
                "daemon",
                "start",
                "--json",
            ],
        );
        assert!(
            start_out.status.success(),
            "pi daemon start failed on valid_agent:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&start_out.stdout),
            String::from_utf8_lossy(&start_out.stderr),
        );
        let start_json: Value =
            serde_json::from_slice(&start_out.stdout).expect("parse start JSON");
        cleanup.pid = start_json["pid"].as_u64().map(|p| p as u32);

        let hardened_mode = fs::metadata(&pre_existing_log)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            hardened_mode, 0o600,
            "expected pre-existing 0644 daemon.log to be hardened to 0600, got {hardened_mode:o}"
        );
        let log_contents = fs::read_to_string(&pre_existing_log).unwrap();
        assert!(
            log_contents.starts_with("pre-existing log entry\n"),
            "daemon.log should open in append mode without truncating prior history"
        );

        let stop_out = run_pi_cli(&project_dir, &valid_agent, &["daemon", "stop"]);
        assert!(stop_out.status.success());
        cleanup.pid = None;
    }
}

#[tokio::test]
async fn cli_attach_takeover_releases_daemon_lease_and_resumes_in_isolated_worktree() {
    use std::io::Write;
    use std::process::Stdio;

    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap();
    let agent_dir = root.join("agent");
    let repo_dir = root.join("payments-repo");
    fs::create_dir_all(&agent_dir).unwrap();
    fs::create_dir_all(&repo_dir).unwrap();

    // Initialize a real Git repository for `workspace_enter(mode: "isolated_worktree")`.
    let git_ok = |args: &[&str]| {
        let out = Command::new("git")
            .current_dir(&repo_dir)
            .args(args)
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    git_ok(&["init", "-b", "main"]);
    git_ok(&["config", "user.email", "pi-test@example.com"]);
    git_ok(&["config", "user.name", "Pi Test"]);
    fs::write(repo_dir.join("README.md"), "# Payments\n").unwrap();
    git_ok(&["add", "README.md"]);
    git_ok(&["commit", "-m", "initial"]);

    let provider = MockOpenAiServer::start(vec![
        // 1. Daemon turn enters `payments` isolated worktree (`pi/<short-id>`).
        ScriptedTurn::ToolCalls(vec![(
            "enter-wt-1",
            "workspace_enter",
            json!({
                "workspace": "payments",
                "mode": "isolated_worktree"
            }),
        )]),
        ScriptedTurn::Reply("Entered isolated worktree in background daemon."),
        // 2. In-process `pi attach --takeover` resumed turn runs `bash("pwd")` inside that worktree!
        ScriptedTurn::ToolCalls(vec![(
            "local-pwd-1",
            "bash",
            json!({
                "command": "pwd"
            }),
        )]),
        ScriptedTurn::Reply("Completed local takeover inside isolated worktree."),
    ])
    .await;

    fs::write(
        agent_dir.join("workspaces.json"),
        serde_json::to_vec(&json!([
            {
                "name": "payments",
                "primaryRoot": repo_dir,
                "roots": []
            }
        ]))
        .unwrap(),
    )
    .unwrap();
    fs::write(
        agent_dir.join("models.json"),
        json!({
            "providers": {
                "daemon-cli-fixture": {
                    "baseUrl": provider.base_url,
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
    fs::write(
        agent_dir.join("settings.json"),
        json!({
            "defaultProvider": "daemon-cli-fixture",
            "defaultModel": "test-model"
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        agent_dir.join("memory.json"),
        r#"{"version":1,"enabled":false}"#,
    )
    .unwrap();

    let mut cleanup = DaemonCleanupGuard {
        cwd: repo_dir.clone(),
        agent_dir: agent_dir.clone(),
        pid: None,
    };

    let start_out = run_pi_cli(
        &repo_dir,
        &agent_dir,
        &[
            "--offline",
            "--no-extensions",
            "--no-mcp",
            "--approve",
            "daemon",
            "start",
            "--webhook-addr",
            "127.0.0.1:0",
            "--webhook-secret",
            "takeover-secret",
            "--idle-ttl-ms",
            "60000",
            "--json",
        ],
    );
    assert!(
        start_out.status.success(),
        "pi daemon start failed: {}",
        String::from_utf8_lossy(&start_out.stderr)
    );
    let start_json: Value = serde_json::from_slice(&start_out.stdout).unwrap();
    cleanup.pid = start_json["pid"].as_u64().map(|p| p as u32);
    let webhook_addr: SocketAddr = start_json["webhookListenAddr"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    let (http_code, _) = post_webhook_json(
        webhook_addr,
        "/v1/inbox/takeover-thread",
        "takeover-secret",
        &json!({
            "text": "Enter payments isolated worktree",
            "dedupeKey": "takeover-1"
        }),
    )
    .await;
    assert_eq!(http_code, 202);

    let ipc_client = DaemonIpcClient::for_agent_dir(&agent_dir);
    let deadline = Instant::now() + Duration::from_secs(10);
    let summary = loop {
        let status = ipc_client.status().await.unwrap();
        if status.inbox.completed == 1 && status.inbox.claimed == 0 && status.inbox.pending == 0 {
            let sessions = ipc_client.list_sessions().await.unwrap();
            assert_eq!(sessions.len(), 1);
            break sessions.into_iter().next().unwrap();
        }
        assert!(Instant::now() < deadline, "timed out waiting for turn 1");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };

    let expected_worktree = fs::canonicalize(
        summary
            .worktree_path
            .as_ref()
            .expect("session should have isolated worktree"),
    )
    .unwrap();
    assert!(
        summary
            .branch
            .as_deref()
            .is_some_and(|b| b.starts_with("pi/"))
    );
    assert_eq!(
        ipc_client.status().await.unwrap().active_in_memory_sessions,
        1
    );

    // Run `pi --print attach <session_id> --takeover` with a follow-up prompt on stdin!
    let mut child = Command::new(env!("CARGO_BIN_EXE_pi"))
        .arg("--cwd")
        .arg(&repo_dir)
        .arg("--agent-dir")
        .arg(&agent_dir)
        .args([
            "--offline",
            "--no-extensions",
            "--no-mcp",
            "--approve",
            "--print",
            "attach",
            &summary.session_id,
            "--takeover",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn pi attach --takeover");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"Check pwd after local takeover\n")
        .unwrap();
    let takeover_out = tokio::task::spawn_blocking(move || child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert!(
        takeover_out.status.success(),
        "pi attach --takeover failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&takeover_out.stdout),
        String::from_utf8_lossy(&takeover_out.stderr),
    );
    assert!(
        String::from_utf8_lossy(&takeover_out.stdout)
            .contains("Completed local takeover inside isolated worktree."),
        "unexpected stdout: {}",
        String::from_utf8_lossy(&takeover_out.stdout)
    );

    // Daemon released its in-memory lease, and the local resumed turn ran `pwd` inside `expected_worktree`
    // while retaining the background daemon's prior transcript!
    assert_eq!(
        ipc_client.status().await.unwrap().active_in_memory_sessions,
        0
    );
    let final_req = provider
        .state
        .lock()
        .unwrap()
        .captured_requests
        .last()
        .cloned()
        .expect("final LLM request");
    let serialized_final_req = final_req.to_string();
    assert!(
        serialized_final_req.contains("Entered isolated worktree in background daemon."),
        "resumed local session must carry prior daemon transcript: {serialized_final_req}"
    );
    assert!(
        serialized_final_req.contains(&expected_worktree.to_string_lossy().to_string()),
        "resumed local `pwd` tool execution must run inside isolated worktree {}: {serialized_final_req}",
        expected_worktree.display()
    );

    let stop_out = run_pi_cli(&repo_dir, &agent_dir, &["daemon", "stop"]);
    assert!(stop_out.status.success());
    cleanup.pid = None;
}

#[tokio::test]
async fn daemon_start_fails_fast_and_surfaces_log_on_invalid_startup_config() {
    let temp = tempfile::tempdir().unwrap();
    let repo_dir = temp.path().join("repo");
    let agent_dir = temp.path().join("agent");
    fs::create_dir_all(&repo_dir).unwrap();
    fs::create_dir_all(&agent_dir).unwrap();

    let started = Instant::now();
    let out = run_pi_cli(
        &repo_dir,
        &agent_dir,
        &[
            "daemon",
            "start",
            "--webhook-addr",
            "0.0.0.0:8787",
            "--webhook-secret",
            "dev-secret",
        ],
    );
    let elapsed = started.elapsed();

    assert!(
        !out.status.success(),
        "non-loopback webhook bind must fail daemon start"
    );
    assert!(
        elapsed < Duration::from_secs(4),
        "deterministic startup InvalidInput must fail fast instead of hitting 10s readiness timeout (took {:?})",
        elapsed
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("must be a loopback IP"),
        "stderr must surface the concrete startup error rather than a generic timeout: {stderr}"
    );
    let log_contents = fs::read_to_string(agent_dir.join("daemon").join("daemon.log"))
        .expect("daemon.log must exist");
    assert!(
        log_contents.contains("must be a loopback IP"),
        "daemon.log must contain the startup error reason, got: {log_contents:?}"
    );
}

#[tokio::test]
async fn cli_reject_silent_dismisses_pending_approval_without_waking_llm() {
    let temp = tempfile::tempdir().unwrap();
    let repo_dir = temp.path().join("repo");
    let agent_dir = temp.path().join("agent");
    fs::create_dir_all(&repo_dir).unwrap();
    fs::create_dir_all(&agent_dir).unwrap();

    // Scripted provider ONLY has 1 turn: the deferred tool call! If `pi reject --silent` woke
    // the LLM, the server would panic on an unexpected 2nd request and fail the test.
    let provider = MockOpenAiServer::start(vec![ScriptedTurn::ToolCalls(vec![(
        "call_defer_silent",
        "bash",
        json!({ "command": "git push origin main" }),
    )])])
    .await;

    let models_json = json!({
        "providers": {
            "mock-openai": {
                "baseUrl": provider.base_url,
                "api": "openai-completions",
                "apiKey": "test-key",
                "models": [{ "id": "test-model", "name": "Test Model" }]
            }
        }
    });
    fs::write(
        agent_dir.join("models.json"),
        serde_json::to_string_pretty(&models_json).unwrap(),
    )
    .unwrap();

    let mut cleanup = DaemonCleanupGuard {
        cwd: repo_dir.clone(),
        agent_dir: agent_dir.clone(),
        pid: None,
    };

    let start_out = run_pi_cli(
        &repo_dir,
        &agent_dir,
        &[
            "--offline",
            "--no-extensions",
            "--no-mcp",
            "daemon",
            "start",
            "--webhook-addr",
            "127.0.0.1:0",
            "--webhook-secret",
            "silent-secret",
            "--json",
        ],
    );
    assert!(
        start_out.status.success(),
        "daemon start failed: {}",
        String::from_utf8_lossy(&start_out.stderr)
    );
    let start_json: Value = serde_json::from_slice(&start_out.stdout).unwrap();
    cleanup.pid = start_json["pid"].as_u64().map(|p| p as u32);
    let webhook_addr: SocketAddr = start_json["webhookListenAddr"]
        .as_str()
        .expect("webhookListenAddr")
        .parse()
        .unwrap();

    let (status_code, resp_body) = post_webhook_json(
        webhook_addr,
        "/v1/inbox/chat",
        "silent-secret",
        &json!({
            "conversationId": "dm-silent",
            "threadId": "t-1",
            "text": "Push to main"
        }),
    )
    .await;
    assert_eq!(status_code, 202, "body={resp_body}");

    let client = DaemonIpcClient::for_agent_dir(&agent_dir);
    let approval_id = {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let status = client.status().await.unwrap();
            if let Some(id) = status.pending_approval_ids.first() {
                break id.clone();
            }
            assert!(Instant::now() < deadline, "timed out waiting for approval");
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    };
    assert_eq!(provider.captured_request_count(), 1);

    let reject_out = run_pi_cli(
        &repo_dir,
        &agent_dir,
        &["reject", &approval_id, "--silent", "--json"],
    );
    assert!(
        reject_out.status.success(),
        "pi reject --silent failed: {}",
        String::from_utf8_lossy(&reject_out.stderr)
    );
    let reject_json: Value = serde_json::from_slice(&reject_out.stdout).unwrap();
    assert_eq!(reject_json["silent"], json!(true));
    assert_eq!(reject_json["wakeReceiptId"], Value::Null);
    assert_eq!(reject_json["approval"]["status"], json!("rejected"));

    // Give the daemon loop a beat to prove no wake occurs.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let post_status = client.status().await.unwrap();
    assert_eq!(post_status.pending_approvals, 0);
    assert_eq!(
        provider.captured_request_count(),
        1,
        "silent reject must not wake the LLM for an extra turn"
    );

    let stop_out = run_pi_cli(&repo_dir, &agent_dir, &["daemon", "stop"]);
    assert!(stop_out.status.success());
    cleanup.pid = None;
}

#[derive(Default)]
struct CliMockFeishuState {
    ws_endpoint_app_ids: Mutex<Vec<String>>,
    ws_connections_opened: std::sync::atomic::AtomicUsize,
    ws_connections_closed: std::sync::atomic::AtomicUsize,
    ws_url: Mutex<String>,
}

struct CliMockFeishuServer {
    base_url: String,
    state: Arc<CliMockFeishuState>,
    task: tokio::task::JoinHandle<()>,
}

impl CliMockFeishuServer {
    async fn start() -> Self {
        use axum::extract::State;
        use axum::extract::ws::{Message as AxumWsMessage, WebSocket, WebSocketUpgrade};
        use axum::routing::{get, post};
        use std::sync::atomic::Ordering;

        let state = Arc::new(CliMockFeishuState::default());
        let app = axum::Router::new()
            .route(
                "/open-apis/auth/v3/tenant_access_token/internal",
                post(|| async {
                    axum::Json(json!({
                        "code": 0,
                        "msg": "ok",
                        "tenant_access_token": "t-cli-mock-tok",
                        "expire": 7200
                    }))
                }),
            )
            .route(
                "/open-apis/bot/v3/info",
                get(|| async {
                    axum::Json(json!({
                        "code": 0,
                        "msg": "ok",
                        "bot": { "open_id": "ou_cli_mock_bot" }
                    }))
                }),
            )
            .route(
                "/callback/ws/endpoint",
                post(
                    |State(state): State<Arc<CliMockFeishuState>>,
                     axum::Json(body): axum::Json<Value>| async move {
                        if let Some(app_id) = body.get("AppID").and_then(Value::as_str) {
                            state
                                .ws_endpoint_app_ids
                                .lock()
                                .unwrap()
                                .push(app_id.to_owned());
                        }
                        let ws_url = state.ws_url.lock().unwrap().clone();
                        axum::Json(json!({
                            "code": 0,
                            "msg": "ok",
                            "data": {
                                "URL": ws_url,
                                "ClientConfig": {
                                    "ReconnectCount": -1,
                                    "ReconnectInterval": 1,
                                    "ReconnectNonce": 0,
                                    "PingInterval": 60
                                }
                            }
                        }))
                    },
                ),
            )
            .route(
                "/ws",
                get(
                    |State(state): State<Arc<CliMockFeishuState>>,
                     ws: WebSocketUpgrade| async move {
                        ws.on_upgrade(move |mut socket: WebSocket| async move {
                            state.ws_connections_opened.fetch_add(1, Ordering::SeqCst);
                            while let Some(Ok(msg)) = socket.recv().await {
                                if matches!(msg, AxumWsMessage::Close(_)) {
                                    break;
                                }
                            }
                            state.ws_connections_closed.fetch_add(1, Ordering::SeqCst);
                        })
                        .into_response()
                    },
                ),
            )
            .with_state(Arc::clone(&state));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        *state.ws_url.lock().unwrap() = format!("ws://{addr}/ws?service_id=101");
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        Self {
            base_url: format!("http://{addr}"),
            state,
            task,
        }
    }
}

impl Drop for CliMockFeishuServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn run_pi_cli_clean_feishu_env(cwd: &Path, agent_dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_pi"))
        .env_remove("FEISHU_APP_ID")
        .env_remove("FEISHU_APP_SECRET")
        .env_remove("FEISHU_DOMAIN")
        .env_remove("FEISHU_CARD_MODE")
        .arg("--cwd")
        .arg(cwd)
        .arg("--agent-dir")
        .arg(agent_dir)
        .args(args)
        .output()
        .expect("run pi binary")
}

fn run_pi_cli_clean_feishu_env_with_timeout(
    cwd: &Path,
    agent_dir: &Path,
    args: &[&str],
    timeout: Duration,
) -> Result<Output, String> {
    use std::process::Stdio;
    let mut child = Command::new(env!("CARGO_BIN_EXE_pi"))
        .env_remove("FEISHU_APP_ID")
        .env_remove("FEISHU_APP_SECRET")
        .env_remove("FEISHU_DOMAIN")
        .env_remove("FEISHU_CARD_MODE")
        .arg("--cwd")
        .arg(cwd)
        .arg("--agent-dir")
        .arg(agent_dir)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn pi binary");

    let deadline = Instant::now() + timeout;
    loop {
        if child.try_wait().expect("poll child").is_some() {
            return Ok(child.wait_with_output().expect("collect output"));
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!(
                "command `pi {}` did not exit within {timeout:?} (expected fast exit 64)",
                args.join(" ")
            ));
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

#[tokio::test]
async fn daemon_rejects_world_readable_channels_json_and_reloads_valid_feishu_config_atomically() {
    use std::sync::atomic::Ordering;

    const SENTINEL_SECRET: &str = "cli_secret_do_not_leak_998877";

    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap();
    let agent_dir = root.join("agent");
    let repo_dir = root.join("repo");
    fs::create_dir_all(&agent_dir).unwrap();
    fs::create_dir_all(&repo_dir).unwrap();

    let mock_feishu = CliMockFeishuServer::start().await;
    let channels_path = agent_dir.join("channels.json");

    let valid_gen1 = json!({
        "feishu": {
            "enabled": true,
            "domain": mock_feishu.base_url,
            "appId": "cli_feishu_gen1",
            "appSecret": SENTINEL_SECRET,
            "cardMode": "auto"
        }
    });

    // 1. World-readable 0644 `channels.json` must fail fast with exit code 64 (EXIT_INVALID_INPUT),
    //    surface a `chmod 600` remediation hint, and NEVER leak `appSecret`.
    #[cfg(unix)]
    {
        use std::os::unix::fs::{PermissionsExt, symlink};

        fs::write(
            &channels_path,
            serde_json::to_string_pretty(&valid_gen1).unwrap(),
        )
        .unwrap();
        fs::set_permissions(&channels_path, fs::Permissions::from_mode(0o644)).unwrap();

        let fg_out = run_pi_cli_clean_feishu_env_with_timeout(
            &repo_dir,
            &agent_dir,
            &[
                "--offline",
                "--no-extensions",
                "--no-mcp",
                "daemon",
                "run",
                "--no-supervisor",
            ],
            Duration::from_secs(4),
        )
        .expect("0644 channels.json must fail fast instead of starting daemon");
        assert_eq!(
            fg_out.status.code(),
            Some(64),
            "0644 channels.json must exit 64 (EXIT_INVALID_INPUT), got {:?}\nstdout: {}\nstderr: {}",
            fg_out.status.code(),
            String::from_utf8_lossy(&fg_out.stdout),
            String::from_utf8_lossy(&fg_out.stderr),
        );
        let fg_stderr = String::from_utf8_lossy(&fg_out.stderr);
        assert!(
            fg_stderr.contains("chmod 600") || fg_stderr.contains("0600"),
            "stderr should guide operator to chmod 600: {fg_stderr}"
        );
        assert!(
            !fg_stderr.contains(SENTINEL_SECRET)
                && !String::from_utf8_lossy(&fg_out.stdout).contains(SENTINEL_SECRET),
            "appSecret must NEVER leak in CLI output: {fg_stderr}"
        );

        let start_bad_out = run_pi_cli_clean_feishu_env(
            &repo_dir,
            &agent_dir,
            &[
                "--offline",
                "--no-extensions",
                "--no-mcp",
                "daemon",
                "start",
            ],
        );
        assert_eq!(
            start_bad_out.status.code(),
            Some(64),
            "pi daemon start on 0644 channels.json must exit 64, got {:?}\nstderr: {}",
            start_bad_out.status.code(),
            String::from_utf8_lossy(&start_bad_out.stderr),
        );
        let start_bad_stderr = String::from_utf8_lossy(&start_bad_out.stderr);
        assert!(
            start_bad_stderr.contains("chmod 600"),
            "pi daemon start stderr should mention chmod 600: {start_bad_stderr}"
        );
        assert!(
            !start_bad_stderr.contains(SENTINEL_SECRET),
            "appSecret must NEVER leak in daemon start stderr: {start_bad_stderr}"
        );
        let daemon_log =
            fs::read_to_string(agent_dir.join("daemon").join("daemon.log")).unwrap_or_default();
        assert!(
            !daemon_log.contains(SENTINEL_SECRET),
            "appSecret must NEVER leak in daemon.log: {daemon_log}"
        );

        // Symlinked `channels.json` must also fail closed with exit 64.
        let real_target = root.join("real-channels.json");
        fs::write(
            &real_target,
            serde_json::to_string_pretty(&valid_gen1).unwrap(),
        )
        .unwrap();
        fs::set_permissions(&real_target, fs::Permissions::from_mode(0o600)).unwrap();
        fs::remove_file(&channels_path).unwrap();
        symlink(&real_target, &channels_path).unwrap();

        let symlink_out = run_pi_cli_clean_feishu_env_with_timeout(
            &repo_dir,
            &agent_dir,
            &[
                "--offline",
                "--no-extensions",
                "--no-mcp",
                "daemon",
                "run",
                "--no-supervisor",
            ],
            Duration::from_secs(4),
        )
        .expect("symlinked channels.json must fail fast instead of starting daemon");
        assert_eq!(
            symlink_out.status.code(),
            Some(64),
            "symlinked channels.json must exit 64, got {:?}\nstderr: {}",
            symlink_out.status.code(),
            String::from_utf8_lossy(&symlink_out.stderr),
        );
        let symlink_stderr = String::from_utf8_lossy(&symlink_out.stderr);
        assert!(
            symlink_stderr.contains("symbolic link") || symlink_stderr.contains("symlink"),
            "symlink rejection should explain symbolic link error: {symlink_stderr}"
        );
        assert!(!symlink_stderr.contains(SENTINEL_SECRET));
        fs::remove_file(&channels_path).unwrap();
    }

    // 2. Write valid `0600` `channels.json` -> `pi daemon start` starts both `feishu` and `local-webhook`.
    fs::write(
        &channels_path,
        serde_json::to_string_pretty(&valid_gen1).unwrap(),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&channels_path, fs::Permissions::from_mode(0o600)).unwrap();
    }

    let mut cleanup = DaemonCleanupGuard {
        cwd: repo_dir.clone(),
        agent_dir: agent_dir.clone(),
        pid: None,
    };

    let start_out = run_pi_cli_clean_feishu_env(
        &repo_dir,
        &agent_dir,
        &[
            "--offline",
            "--no-extensions",
            "--no-mcp",
            "daemon",
            "start",
            "--webhook-addr",
            "127.0.0.1:0",
            "--webhook-secret",
            "reload-webhook-secret",
            "--json",
        ],
    );
    assert!(
        start_out.status.success(),
        "pi daemon start with 0600 channels.json failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&start_out.stdout),
        String::from_utf8_lossy(&start_out.stderr),
    );
    let start_json: Value = serde_json::from_slice(&start_out.stdout).expect("parse start JSON");
    cleanup.pid = start_json["pid"].as_u64().map(|p| p as u32);
    let initial_webhook_addr = start_json["webhookListenAddr"]
        .as_str()
        .expect("webhookListenAddr present")
        .to_owned();
    assert_eq!(start_json["channelGeneration"].as_u64(), Some(1));
    let active_channels: Vec<&str> = start_json["activeChannels"]
        .as_array()
        .expect("activeChannels array")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(
        active_channels.contains(&"feishu") && active_channels.contains(&"local-webhook"),
        "expected both feishu and local-webhook active, got {active_channels:?}"
    );

    // Wait until gen 1 Feishu WS connects to the mock server with `cli_feishu_gen1`.
    let connect_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if mock_feishu
            .state
            .ws_connections_opened
            .load(Ordering::SeqCst)
            >= 1
            && mock_feishu
                .state
                .ws_endpoint_app_ids
                .lock()
                .unwrap()
                .iter()
                .any(|id| id == "cli_feishu_gen1")
        {
            break;
        }
        assert!(
            Instant::now() < connect_deadline,
            "timed out waiting for gen 1 Feishu WS connection"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // 3a. Failed reload due to `0644` permissions -> rejected atomically; prior gen 1 & live webhook preserved!
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&channels_path, fs::Permissions::from_mode(0o644)).unwrap();

        let bad_perm_reload =
            run_pi_cli_clean_feishu_env(&repo_dir, &agent_dir, &["daemon", "reload"]);
        assert!(
            !bad_perm_reload.status.success(),
            "reload on 0644 channels.json must fail"
        );
        let err_text = String::from_utf8_lossy(&bad_perm_reload.stderr);
        assert!(
            err_text.contains("chmod 600"),
            "reload failure must explain chmod 600: {err_text}"
        );
        assert!(!err_text.contains(SENTINEL_SECRET));

        let status_after_perm =
            run_pi_cli_clean_feishu_env(&repo_dir, &agent_dir, &["daemon", "status", "--json"]);
        assert!(status_after_perm.status.success());
        let st: Value = serde_json::from_slice(&status_after_perm.stdout).unwrap();
        assert_eq!(st["channelGeneration"].as_u64(), Some(1));
        assert_eq!(
            st["webhookListenAddr"].as_str(),
            Some(initial_webhook_addr.as_str()),
            "failed reload must never clobber the active webhook listener handle"
        );
    }

    // 3b. Failed reload due to invalid JSON -> rejected without leaking secret; gen 1 stays intact.
    fs::write(
        &channels_path,
        format!(r#"{{ "feishu": {{ "appSecret": "{SENTINEL_SECRET}", broken_json"#),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&channels_path, fs::Permissions::from_mode(0o600)).unwrap();
    }
    let bad_json_reload = run_pi_cli_clean_feishu_env(&repo_dir, &agent_dir, &["daemon", "reload"]);
    assert!(!bad_json_reload.status.success());
    let bad_json_stderr = String::from_utf8_lossy(&bad_json_reload.stderr);
    assert!(
        !bad_json_stderr.contains(SENTINEL_SECRET),
        "malformed channels.json error must NEVER leak appSecret: {bad_json_stderr}"
    );
    let status_after_json =
        run_pi_cli_clean_feishu_env(&repo_dir, &agent_dir, &["daemon", "status", "--json"]);
    let st_json: Value = serde_json::from_slice(&status_after_json.stdout).unwrap();
    assert_eq!(st_json["channelGeneration"].as_u64(), Some(1));
    assert_eq!(
        st_json["webhookListenAddr"].as_str(),
        Some(initial_webhook_addr.as_str())
    );

    // 3c. Failed reload due to invalid domain -> rejected without leaking secret; gen 1 stays intact.
    let invalid_domain = json!({
        "feishu": {
            "enabled": true,
            "domain": "ftp://invalid-feishu.example",
            "appId": "cli_feishu_bad",
            "appSecret": SENTINEL_SECRET
        }
    });
    fs::write(
        &channels_path,
        serde_json::to_string_pretty(&invalid_domain).unwrap(),
    )
    .unwrap();
    let bad_domain_reload =
        run_pi_cli_clean_feishu_env(&repo_dir, &agent_dir, &["daemon", "reload"]);
    assert!(!bad_domain_reload.status.success());
    assert!(
        !String::from_utf8_lossy(&bad_domain_reload.stderr).contains(SENTINEL_SECRET),
        "invalid domain error must not leak appSecret"
    );
    let status_after_domain =
        run_pi_cli_clean_feishu_env(&repo_dir, &agent_dir, &["daemon", "status", "--json"]);
    let st_domain: Value = serde_json::from_slice(&status_after_domain.stdout).unwrap();
    assert_eq!(st_domain["channelGeneration"].as_u64(), Some(1));
    assert_eq!(
        st_domain["webhookListenAddr"].as_str(),
        Some(initial_webhook_addr.as_str())
    );
    assert_eq!(
        mock_feishu
            .state
            .ws_connections_closed
            .load(Ordering::SeqCst),
        0,
        "failed reloads must NOT close or disrupt the gen 1 Feishu WS connection"
    );

    // 4. Write valid updated `0600` `channels.json` -> `pi daemon reload` swaps cleanly to gen 2!
    let valid_gen2 = json!({
        "feishu": {
            "enabled": true,
            "domain": mock_feishu.base_url,
            "appId": "cli_feishu_gen2",
            "appSecret": SENTINEL_SECRET,
            "cardMode": "patch"
        }
    });
    fs::write(
        &channels_path,
        serde_json::to_string_pretty(&valid_gen2).unwrap(),
    )
    .unwrap();

    let good_reload =
        run_pi_cli_clean_feishu_env(&repo_dir, &agent_dir, &["daemon", "reload", "--json"]);
    assert!(
        good_reload.status.success(),
        "valid reload failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&good_reload.stdout),
        String::from_utf8_lossy(&good_reload.stderr),
    );
    let reload_json: Value = serde_json::from_slice(&good_reload.stdout).unwrap();
    assert_eq!(reload_json["channelGeneration"].as_u64(), Some(2));
    let gen2_channels: Vec<&str> = reload_json["activeChannels"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(gen2_channels.contains(&"feishu") && gen2_channels.contains(&"local-webhook"));

    // Wait for gen 1 WS to drain/close and gen 2 WS (`cli_feishu_gen2`) to connect.
    let reload_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if mock_feishu
            .state
            .ws_connections_closed
            .load(Ordering::SeqCst)
            >= 1
            && mock_feishu
                .state
                .ws_connections_opened
                .load(Ordering::SeqCst)
                >= 2
            && mock_feishu
                .state
                .ws_endpoint_app_ids
                .lock()
                .unwrap()
                .iter()
                .any(|id| id == "cli_feishu_gen2")
        {
            break;
        }
        assert!(
            Instant::now() < reload_deadline,
            "timed out waiting for gen 2 Feishu WS swap (opened={}, closed={}, app_ids={:?})",
            mock_feishu
                .state
                .ws_connections_opened
                .load(Ordering::SeqCst),
            mock_feishu
                .state
                .ws_connections_closed
                .load(Ordering::SeqCst),
            mock_feishu.state.ws_endpoint_app_ids.lock().unwrap(),
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let webhook_deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let final_status =
            run_pi_cli_clean_feishu_env(&repo_dir, &agent_dir, &["daemon", "status", "--json"]);
        assert!(final_status.status.success());
        let final_st: Value = serde_json::from_slice(&final_status.stdout).unwrap();
        assert_eq!(final_st["channelGeneration"].as_u64(), Some(2));
        if final_st["webhookListenAddr"].as_str().is_some() {
            break;
        }
        assert!(
            Instant::now() < webhook_deadline,
            "timed out waiting for live webhookListenAddr on gen 2: {final_st}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let stop_out = run_pi_cli_clean_feishu_env(&repo_dir, &agent_dir, &["daemon", "stop"]);
    assert!(stop_out.status.success());
    cleanup.pid = None;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_daemon_dream_force_status_and_channels_json_dreaming_hot_reload() {
    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap();
    let agent_dir = root.join("agent");
    let project_dir = root.join("project");
    fs::create_dir_all(&agent_dir).unwrap();
    fs::create_dir_all(&project_dir).unwrap();

    let note_path = agent_dir.join("daemon/home/notes/cli-dream.md");
    let index_path = agent_dir.join("daemon/home/index.md");

    let provider = MockOpenAiServer::start(vec![
        ScriptedTurn::ToolCalls(vec![
            (
                "cli-dream-write-note",
                "write",
                json!({ "path": &note_path, "content": "# CLI Dream\nConsolidated.\n" }),
            ),
            (
                "cli-dream-write-idx",
                "write",
                json!({ "path": &index_path, "content": "# Personal Notes Index\n- [notes/cli-dream.md]: CLI dream note\n" }),
            ),
        ]),
        ScriptedTurn::Reply("CLI Dreaming force pass completed."),
    ])
    .await;

    fs::write(
        agent_dir.join("models.json"),
        json!({
            "providers": {
                "daemon-cli-fixture": {
                    "baseUrl": provider.base_url,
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
    fs::write(
        agent_dir.join("settings.json"),
        json!({
            "defaultProvider": "daemon-cli-fixture",
            "defaultModel": "test-model"
        })
        .to_string(),
    )
    .unwrap();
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
                    "minIdleMs": 60000
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&channels_path, fs::Permissions::from_mode(0o600)).unwrap();
    }

    let mut cleanup = DaemonCleanupGuard {
        cwd: project_dir.clone(),
        agent_dir: agent_dir.clone(),
        pid: None,
    };

    let start_out = run_pi_cli(
        &project_dir,
        &agent_dir,
        &[
            "--offline",
            "--no-extensions",
            "--no-mcp",
            "daemon",
            "start",
            "--json",
        ],
    );
    assert!(
        start_out.status.success(),
        "pi daemon start failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&start_out.stdout),
        String::from_utf8_lossy(&start_out.stderr),
    );
    let start_json: Value = serde_json::from_slice(&start_out.stdout).unwrap();
    cleanup.pid = start_json["pid"].as_u64().map(|p| p as u32);
    assert_eq!(start_json["permissionMode"], "plan");

    // 1. `pi daemon dream --json` without `--force` when clean -> 0-token `skipped_no_activity`.
    let clean_out = run_pi_cli(&project_dir, &agent_dir, &["daemon", "dream", "--json"]);
    assert!(
        clean_out.status.success(),
        "pi daemon dream failed: {}",
        String::from_utf8_lossy(&clean_out.stderr)
    );
    let clean_json: Value = serde_json::from_slice(&clean_out.stdout).unwrap();
    assert_eq!(clean_json["status"], "skipped_no_activity");
    assert_eq!(provider.captured_request_count(), 0);

    // 2. `pi daemon dream --force --json` bypasses `enabled: false` and `plan` mode, updating notes + index.
    let force_out = run_pi_cli(
        &project_dir,
        &agent_dir,
        &["daemon", "dream", "--force", "--json"],
    );
    assert!(
        force_out.status.success(),
        "pi daemon dream --force failed: {}",
        String::from_utf8_lossy(&force_out.stderr)
    );
    let force_json: Value = serde_json::from_slice(&force_out.stdout).unwrap();
    assert_eq!(force_json["status"], "completed");
    assert_eq!(provider.captured_request_count(), 2);
    assert!(
        fs::read_to_string(&note_path)
            .unwrap()
            .contains("Consolidated.")
    );
    assert!(
        fs::read_to_string(&index_path)
            .unwrap()
            .contains("notes/cli-dream.md")
    );

    // 3. Human `pi daemon status` prints Dreaming summary and notes count.
    let status_out = run_pi_cli(&project_dir, &agent_dir, &["daemon", "status"]);
    assert!(status_out.status.success());
    let status_text = String::from_utf8_lossy(&status_out.stdout);
    assert!(
        status_text.contains("Dreaming:")
            && status_text.contains("completed")
            && status_text.contains("notes: 1"),
        "expected Dreaming status line in output:\n{status_text}"
    );

    // 4. `pi daemon reload` hot-reloads `channels.json` `"daemon": { "dreaming": ... }`.
    fs::write(
        &channels_path,
        serde_json::to_string_pretty(&json!({
            "daemon": {
                "permissionMode": "auto",
                "dreaming": {
                    "enabled": true,
                    "intervalMs": 3600000,
                    "minIdleMs": 5000
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();
    let reload_out = run_pi_cli(&project_dir, &agent_dir, &["daemon", "reload", "--json"]);
    assert!(
        reload_out.status.success(),
        "pi daemon reload failed: {}",
        String::from_utf8_lossy(&reload_out.stderr)
    );
    let status_after = run_pi_cli(&project_dir, &agent_dir, &["daemon", "status", "--json"]);
    let status_after_json: Value = serde_json::from_slice(&status_after.stdout).unwrap();
    assert_eq!(status_after_json["permissionMode"], "auto");

    let stop_out = run_pi_cli(&project_dir, &agent_dir, &["daemon", "stop"]);
    assert!(stop_out.status.success());
    cleanup.pid = None;
}
