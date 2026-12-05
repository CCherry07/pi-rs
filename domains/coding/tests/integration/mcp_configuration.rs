use std::fs;
use std::sync::Arc;

const EMPTY: &str = "{\n  \"version\": 1,\n  \"mcpServers\": {}\n}\n";

#[tokio::test]
async fn invalid_reload_keeps_previous_generation_and_acp_mode_skips_files() {
    let dir = tempfile::tempdir().unwrap();
    let agent = dir.path().join("agent");
    let project = dir.path().join("project");
    fs::create_dir_all(&agent).unwrap();
    fs::create_dir_all(&project).unwrap();
    fs::write(
        agent.join("memory.json"),
        r#"{"version":1,"enabled":false}"#,
    )
    .unwrap();
    let mut config = pi_coding::Config::new(project.clone(), agent.clone());
    config.discover_extensions = false;
    config.trust_override = Some(false);
    let pi = pi_coding::Pi::builder(config.clone()).build().unwrap();
    let session = pi
        .sessions()
        .create_session(
            pi_coding::CreateSessionOptionsWorkspaceExt::with_cwd(
                pi_session::CreateSessionOptions::jsonl(agent.join("test.jsonl")),
                &project,
            )
            .unwrap(),
        )
        .await
        .unwrap();
    assert!(
        session
            .current()
            .catalog()
            .command_specs()
            .iter()
            .any(|spec| spec.name == "mcp")
    );
    let before = session.current();
    before.prompt("/mcp paths").await.unwrap();
    fs::write(agent.join("mcp.json"), "invalid").unwrap();
    assert!(session.reload().await.is_err());
    assert!(Arc::ptr_eq(&before, &session.current()));
    assert!(!agent.join("test.jsonl").exists());
    fs::write(agent.join("mcp.json"), EMPTY).unwrap();
    session.current().prompt("/mcp reload").await.unwrap();
    assert!(!Arc::ptr_eq(&before, &session.current()));
    assert!(!agent.join("test.jsonl").exists());
    fs::write(agent.join("mcp.json"), "invalid").unwrap();
    config.load_mcp_config = false;
    let isolated = pi_coding::Pi::builder(config).build().unwrap();
    let acp = isolated
        .sessions()
        .create_session(
            pi_coding::CreateSessionOptionsWorkspaceExt::with_cwd(
                pi_session::CreateSessionOptions::jsonl(agent.join("acp.jsonl")),
                &project,
            )
            .unwrap(),
        )
        .await
        .unwrap();
    assert!(
        !acp.current()
            .catalog()
            .command_specs()
            .iter()
            .any(|spec| spec.name == "mcp")
    );
    pi.sessions().shutdown().await.unwrap();
    isolated.sessions().shutdown().await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn local_value_helpers_run_once_per_open_not_unchanged_reload_metadata_or_acp() {
    use serde_json::json;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let app = axum::Router::new().route(
        "/mcp",
        axum::routing::post(|| async {
            (
                axum::http::StatusCode::UNAUTHORIZED,
                [("www-authenticate", "Bearer realm=fixture")],
            )
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    let agent = dir.path().join("agent");
    let project = dir.path().join("project");
    fs::create_dir(&agent).unwrap();
    fs::create_dir_all(project.join(".pi")).unwrap();
    fs::write(
        agent.join("mcp.json"),
        json!({"mcpServers":{"account":{
            "url":url, "headers":{"Authorization":"!printf x >> count; printf 'Bearer fixture'"}
        }}})
        .to_string(),
    )
    .unwrap();
    fs::write(
        project.join(".pi/mcp.json"),
        json!({"mcpServers":{"ignored":{
            "command":"never-start", "env":{"PRIVATE":"!touch forbidden; printf secret"}
        }}})
        .to_string(),
    )
    .unwrap();
    let mut config = pi_coding::Config::new(project.clone(), agent.clone());
    config.discover_extensions = false;
    config.trust_override = Some(false);
    config.features = pi_coding::Features::none();
    let pi = pi_coding::Pi::builder(config.clone()).build().unwrap();
    assert!(!project.join("count").exists());
    let path = agent.join("draft.jsonl");
    let session = pi
        .sessions()
        .create_session(
            pi_coding::CreateSessionOptionsWorkspaceExt::with_cwd(
                pi_session::CreateSessionOptions::jsonl(&path),
                &project,
            )
            .unwrap(),
        )
        .await
        .unwrap();
    // Command-produced Authorization remains static, not managed OAuth.
    super::mcp_test_support::wait_for_status(&session, "account", "failed").await;
    assert!(!agent.join("mcp-auth.json").exists());
    assert_eq!(fs::read(project.join("count")).unwrap(), b"x");
    session.current().catalog().command_completions();
    session.current().prompt("/mcp paths").await.unwrap();
    assert_eq!(fs::read(project.join("count")).unwrap(), b"x");
    session.reload().await.unwrap();
    assert_eq!(fs::read(project.join("count")).unwrap(), b"x");
    session
        .current()
        .prompt("/mcp reconnect account")
        .await
        .unwrap();
    super::mcp_test_support::wait_for_status(&session, "account", "failed").await;
    assert_eq!(fs::read(project.join("count")).unwrap(), b"xx");
    // An effective local-input change, unlike an unchanged generation rebuild,
    // creates exactly one new open and therefore one helper execution.
    fs::write(
        agent.join("mcp.json"),
        json!({"mcpServers":{"account":{
            "url":url, "headers":{"Authorization":"!printf x >> count; printf 'Bearer changed-fixture'"}
        }}}).to_string(),
    ).unwrap();
    session.reload().await.unwrap();
    super::mcp_test_support::wait_for_status(&session, "account", "failed").await;
    assert!(!agent.join("mcp-auth.json").exists());
    assert_eq!(fs::read(project.join("count")).unwrap(), b"xxx");
    session.reload().await.unwrap();
    assert_eq!(fs::read(project.join("count")).unwrap(), b"xxx");
    assert!(!project.join("forbidden").exists());
    assert!(!path.exists());
    config.load_mcp_config = false;
    let isolated = pi_coding::Pi::builder(config).build().unwrap();
    let acp = isolated
        .sessions()
        .create_session(
            pi_coding::CreateSessionOptionsWorkspaceExt::with_cwd(
                pi_session::CreateSessionOptions::jsonl(agent.join("acp.jsonl")),
                &project,
            )
            .unwrap(),
        )
        .await
        .unwrap();
    assert!(
        !acp.current()
            .catalog()
            .command_specs()
            .iter()
            .any(|command| command.name == "mcp")
    );
    assert_eq!(fs::read(project.join("count")).unwrap(), b"xxx");
    assert!(!project.join("forbidden").exists());
    assert!(!agent.join("acp.jsonl").exists());
    pi.sessions().shutdown().await.unwrap();
    isolated.sessions().shutdown().await.unwrap();
    server.abort();
}
