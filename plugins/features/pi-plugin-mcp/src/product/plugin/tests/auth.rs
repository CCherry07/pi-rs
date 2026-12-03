use super::*;
use crate::{
    McpOAuthCredentialStore, McpOAuthError, McpOAuthHost, McpOAuthLoginRequest, McpOAuthPrompt,
    McpOAuthTokens,
};
use axum::response::IntoResponse;
use serde_json::{Value, json};

struct ScriptedRedirect;
#[async_trait]
impl McpOAuthHost for ScriptedRedirect {
    async fn sign_in(
        &self,
        request: McpOAuthLoginRequest,
        _: Arc<dyn McpOAuthPrompt>,
        signal: pi_core::AbortSignal,
    ) -> Result<(), McpOAuthError> {
        let (mut flow, redirect) = request
            .start("http://127.0.0.1:53682/callback", signal.clone())
            .await?;
        flow.complete_redirect_url(
            &format!(
                "{}?code=fixture-code&state={}",
                redirect.redirect_url, redirect.state
            ),
            signal,
        )
        .await
    }
}

#[tokio::test]
async fn semantic_auth_mutations_reload_and_notify_only_through_the_replacement_context() {
    for (login, named) in [(true, true), (true, false), (false, true), (false, false)] {
        for reload_succeeds in [true, false] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let origin = format!("http://{}", listener.local_addr().unwrap());
            let metadata = json!({"issuer":origin,"authorization_endpoint":format!("{origin}/authorize"),"token_endpoint":format!("{origin}/token"),"code_challenge_methods_supported":["S256"]});
            let app = axum::Router::new()
                .route("/metadata",axum::routing::get(move || {let metadata = metadata.clone(); async move {axum::Json(metadata)}}))
                .route("/token",axum::routing::post(|body:String| async move {
                    assert!(body.contains("code=fixture-code") && body.contains("code_verifier="));
                    axum::Json(json!({"access_token":"fixture-access","token_type":"Bearer","expires_in":3600}))
                }))
                .route("/mcp",axum::routing::post(|headers:axum::http::HeaderMap,axum::Json(request):axum::Json<Value>| async move {
                    if headers.get("authorization").and_then(|header| header.to_str().ok()) != Some("Bearer fixture-access") {
                        return (axum::http::StatusCode::UNAUTHORIZED,[("www-authenticate","Bearer realm=fixture")]).into_response();
                    }
                    if request["id"].is_null() {return axum::http::StatusCode::ACCEPTED.into_response();}
                    if request["method"] == "initialize" {
                        axum::Json(json!({"jsonrpc":"2.0","id":request["id"],"result":{"protocolVersion":"2025-03-26","capabilities":{},"serverInfo":{"name":"fixture","version":"1"}}})).into_response()
                    } else {
                        axum::Json(json!({"jsonrpc":"2.0","id":request["id"],"error":{"code":-32601,"message":"Use initialize"}})).into_response()
                    }
                }));
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let directory = tempfile::tempdir().unwrap();
            std::fs::write(directory.path().join("mcp.json"),json!({"mcpServers":{"account":{"url":format!("{origin}/mcp"),"oauth":{"clientId":"fixture","authServerMetadataUrl":format!("{origin}/metadata")}}}}).to_string()).unwrap();
            let library = McpLibrary::new(directory.path(), None, false)
                .with_oauth_host(Arc::new(ScriptedRedirect));
            if !login {
                McpOAuthCredentialStore::new(directory.path().join("mcp-auth.json"))
                    .save_tokens(
                        "account",
                        &format!("{origin}/mcp"),
                        "fixture",
                        McpOAuthTokens {
                            access_token: "fixture-access".into(),
                            token_type: "Bearer".into(),
                            refresh_token: None,
                            expires_in: None,
                            scope: None,
                        },
                    )
                    .unwrap();
            }
            let command = McpCommand {
                rows: library.read(McpScope::Global).unwrap().servers,
                library: library.clone(),
                pool: McpToolSet::connect_with_policies(vec![]).await.unwrap(),
            };
            let next_access = Arc::new(ManagerAccess::new(vec![], None));
            let next = reload_succeeds.then(|| PluginContextEpoch::new(next_access.clone()));
            let access = Arc::new(ManagerAccess::new(vec![], next));
            let epoch = PluginContextEpoch::new(access.clone());
            *access.old.lock().unwrap() = Some(epoch.clone());
            let context = CommandContext::with_plugin_context(
                directory.path().into(),
                pi_core::AbortHandle::new().1,
                epoch.command_context(),
            );
            let result = command
                .execute(
                    context.clone(),
                    format!(
                        "{}{}",
                        if login { "login" } else { "logout" },
                        if named { " account" } else { "" }
                    ),
                )
                .await;
            assert_eq!(access.reloads.load(std::sync::atomic::Ordering::SeqCst), 1);
            assert_eq!(
                library.has_oauth_credentials("account").unwrap(),
                login,
                "disk auth mutation survives reload failure"
            );
            assert!(
                access.notices.lock().unwrap().is_empty(),
                "no success on retired/failed old context"
            );
            if reload_succeeds {
                result.unwrap();
                assert!(matches!(
                    context.ui.is_available(),
                    Err(pi_plugin::PluginContextError::Retired)
                ));
                let notices = next_access.notices.lock().unwrap();
                assert_eq!(notices.len(), 1);
                assert!(notices[0].contains(if login { "Signed in" } else { "Signed out" }));
            } else {
                assert!(
                    result
                        .unwrap_err()
                        .to_string()
                        .contains("previous generation remains active")
                );
                assert!(context.ui.is_available().unwrap());
                assert!(next_access.notices.lock().unwrap().is_empty());
            }
            access.old.lock().unwrap().take();
            assert!(!directory.path().join("sessions").exists());
            server.abort();
        }
    }
}

#[tokio::test]
async fn supervised_login_escalates_step_up_challenge_and_unions_granted_scopes() {
    let authorization_scopes = Arc::new(Mutex::new(Vec::<String>::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let prm = json!({
        "resource": format!("{origin}/mcp"),
        "authorization_servers": [origin],
        "scopes_supported": ["mcp:profile"]
    });
    let metadata = json!({
        "issuer": origin,
        "authorization_endpoint": format!("{origin}/authorize"),
        "token_endpoint": format!("{origin}/token"),
        "code_challenge_methods_supported": ["S256"]
    });
    let token_scopes = authorization_scopes.clone();
    let mcp_origin = origin.clone();
    let app = axum::Router::new()
        .route(
            "/.well-known/oauth-protected-resource/mcp",
            axum::routing::get(move || {
                let prm = prm.clone();
                async move { axum::Json(prm) }
            }),
        )
        .route(
            "/.well-known/oauth-authorization-server",
            axum::routing::get(move || {
                let metadata = metadata.clone();
                async move { axum::Json(metadata) }
            }),
        )
        .route(
            "/token",
            axum::routing::post(move |body: String| {
                let token_scopes = token_scopes.clone();
                async move {
                    assert!(body.contains("code=fixture-code") && body.contains("code_verifier="));
                    let granted = token_scopes
                        .lock()
                        .unwrap()
                        .last()
                        .cloned()
                        .unwrap_or_default();
                    let access_token = if granted.contains("mcp:basic") && granted.contains("mcp:write") {
                        "token-escalated"
                    } else {
                        "token-basic"
                    };
                    axum::Json(json!({
                        "access_token": access_token,
                        "token_type": "Bearer",
                        "expires_in": 3600,
                        "scope": granted
                    }))
                }
            }),
        )
        .route(
            "/mcp",
            axum::routing::post(move |headers: axum::http::HeaderMap, axum::Json(request): axum::Json<Value>| {
                let mcp_origin = mcp_origin.clone();
                async move {
                    let bearer = headers
                        .get("authorization")
                        .and_then(|value| value.to_str().ok());
                    if bearer.is_none() {
                        return (
                            axum::http::StatusCode::UNAUTHORIZED,
                            [(
                                "www-authenticate",
                                format!(
                                    "Bearer scope=\"mcp:basic\", resource_metadata=\"{mcp_origin}/.well-known/oauth-protected-resource/mcp\""
                                ),
                            )],
                        )
                            .into_response();
                    }
                    let method = request["method"].as_str().unwrap_or_default();
                    if method == "tools/call" && bearer != Some("Bearer token-escalated") {
                        return (
                            axum::http::StatusCode::FORBIDDEN,
                            [(
                                "www-authenticate",
                                format!(
                                    "Bearer error=\"insufficient_scope\", scope=\"mcp:write\", resource_metadata=\"{mcp_origin}/.well-known/oauth-protected-resource/mcp\""
                                ),
                            )],
                        )
                            .into_response();
                    }
                    if bearer != Some("Bearer token-basic") && bearer != Some("Bearer token-escalated") {
                        return axum::http::StatusCode::FORBIDDEN.into_response();
                    }
                    if request["id"].is_null() {
                        return axum::http::StatusCode::ACCEPTED.into_response();
                    }
                    let result = match method {
                        "server/discover" => {
                            return axum::Json(json!({
                                "jsonrpc": "2.0",
                                "id": request["id"],
                                "error": { "code": -32601, "message": "Use initialize" }
                            }))
                            .into_response();
                        }
                        "initialize" => json!({
                            "protocolVersion": "2025-11-25",
                            "capabilities": { "tools": {} },
                            "serverInfo": { "name": "step-up-fixture", "version": "1" }
                        }),
                        "tools/list" => json!({
                            "tools": [{ "name": "write_item", "inputSchema": { "type": "object" } }]
                        }),
                        "tools/call" => json!({
                            "content": [{ "type": "text", "text": "escalated-ok" }]
                        }),
                        other => panic!("unexpected method {other}"),
                    };
                    axum::Json(json!({ "jsonrpc": "2.0", "id": request["id"], "result": result })).into_response()
                }
            }),
        );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    struct RecordingRedirect(Arc<Mutex<Vec<String>>>);
    #[async_trait]
    impl McpOAuthHost for RecordingRedirect {
        async fn sign_in(
            &self,
            request: McpOAuthLoginRequest,
            _: Arc<dyn McpOAuthPrompt>,
            signal: pi_core::AbortSignal,
        ) -> Result<(), McpOAuthError> {
            let (mut flow, redirect) = request
                .start("http://127.0.0.1:53682/callback", signal.clone())
                .await?;
            let url = url::Url::parse(&redirect.authorization_url).unwrap();
            let scope = url
                .query_pairs()
                .find_map(|(k, v)| (k == "scope").then(|| v.into_owned()))
                .unwrap_or_default();
            self.0.lock().unwrap().push(scope);
            flow.complete_redirect_url(
                &format!(
                    "{}?code=fixture-code&state={}",
                    redirect.redirect_url, redirect.state
                ),
                signal,
            )
            .await
        }
    }

    let directory = tempfile::tempdir().unwrap();
    std::fs::write(
        directory.path().join("mcp.json"),
        json!({
            "mcpServers": {
                "account": {
                    "url": format!("{origin}/mcp"),
                    "exposure": "direct",
                    "oauth": { "clientId": "fixture-client" }
                }
            }
        })
        .to_string(),
    )
    .unwrap();
    let store = McpOAuthCredentialStore::memory();
    let library = McpLibrary::new(directory.path(), None, false)
        .with_client_auth(crate::McpClientAuth::default().with_oauth_store(store))
        .with_oauth_host(Arc::new(RecordingRedirect(authorization_scopes.clone())));
    let supervisor = crate::McpSupervisor::new();

    // 1. Initial supervised generation observes 401 NeedsAuth.
    let first = library
        .prepare_supervised_generation(supervisor.clone(), Default::default())
        .await
        .unwrap();
    assert!(matches!(
        first.server_readiness["account"],
        crate::McpServerReadiness::NeedsAuth(_)
    ));
    let (_, first_registry) = pi_plugin::RegistriesBuilder::new()
        .register_plugins(vec![first.plugin.clone()])
        .unwrap();
    let session_ctx = {
        let access = Arc::new(ManagerAccess::new(vec![], None));
        let epoch = PluginContextEpoch::new(access);
        let parts = epoch.context();
        let mut ctx = pi_plugin::SessionPluginContext::unavailable_for_testing(
            PluginId::new("mcp"),
            1,
            pi_plugin::SessionIdentity {
                id: "step-up".into(),
                path: directory.path().join("session.jsonl"),
                cwd: directory.path().into(),
                parent_session_id: None,
            },
        );
        ctx.session = parts.session;
        ctx.ui = parts.ui;
        ctx
    };
    first
        .plugin
        .session_start(
            &session_ctx,
            &pi_plugin::SessionStartEvent {
                reason: pi_plugin::SessionStartReason::Startup,
                previous_session_file: None,
            },
        )
        .await
        .unwrap();

    // 2. First `/mcp login account` requests mcp:basic (+ PRM mcp:profile).
    let next_access = Arc::new(ManagerAccess::new(vec![], None));
    let access = Arc::new(ManagerAccess::new(
        vec![],
        Some(PluginContextEpoch::new(next_access)),
    ));
    let epoch = PluginContextEpoch::new(access.clone());
    *access.old.lock().unwrap() = Some(epoch.clone());
    first_registry
        .command("mcp")
        .unwrap()
        .execute(
            CommandContext::with_plugin_context(
                directory.path().into(),
                pi_core::AbortHandle::new().1,
                epoch.command_context(),
            ),
            "login account".into(),
        )
        .await
        .unwrap();

    let second = library
        .prepare_supervised_generation(supervisor.clone(), Default::default())
        .await
        .unwrap();
    assert!(matches!(
        second.server_readiness["account"],
        crate::McpServerReadiness::Ready
    ));
    let (_, second_registry) = pi_plugin::RegistriesBuilder::new()
        .register_plugins(vec![second.plugin.clone()])
        .unwrap();
    first
        .plugin
        .session_shutdown(
            &session_ctx,
            &pi_plugin::SessionShutdownEvent {
                reason: pi_plugin::SessionShutdownReason::Reload,
                target_session_file: None,
            },
        )
        .await
        .unwrap();
    drop(first.readiness_watch);
    second
        .plugin
        .session_start(
            &session_ctx,
            &pi_plugin::SessionStartEvent {
                reason: pi_plugin::SessionStartReason::Reload,
                previous_session_file: None,
            },
        )
        .await
        .unwrap();

    // 3. Tool call hits 403 insufficient_scope (mcp:write) and marks the supervised slot NeedsAuth.
    let tool = second_registry.tool("mcp__account__write_item").unwrap();
    let (updates, _) = pi_plugin::ToolUpdateSink::channel();
    let err = tool
        .execute(
            pi_plugin::ToolContext::standalone(
                directory.path().into(),
                pi_core::AbortHandle::new().1,
            ),
            "call-1".into(),
            Arc::from(serde_json::value::to_raw_value(&json!({})).unwrap()),
            updates,
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("requires authorization"));

    // 4. Second `/mcp login account` consumes the step-up challenge without a false-positive
    //    connect_probe and requests the union of previously granted + newly challenged scopes.
    let next_access2 = Arc::new(ManagerAccess::new(vec![], None));
    let access2 = Arc::new(ManagerAccess::new(
        vec![],
        Some(PluginContextEpoch::new(next_access2)),
    ));
    let epoch2 = PluginContextEpoch::new(access2.clone());
    *access2.old.lock().unwrap() = Some(epoch2.clone());
    second_registry
        .command("mcp")
        .unwrap()
        .execute(
            CommandContext::with_plugin_context(
                directory.path().into(),
                pi_core::AbortHandle::new().1,
                epoch2.command_context(),
            ),
            "login account".into(),
        )
        .await
        .unwrap();

    let recorded_scopes = authorization_scopes.lock().unwrap().clone();
    assert_eq!(recorded_scopes.len(), 2);
    assert!(recorded_scopes[0].contains("mcp:basic"));
    assert!(!recorded_scopes[0].contains("mcp:write"));
    assert!(
        recorded_scopes[1].contains("mcp:basic") && recorded_scopes[1].contains("mcp:write"),
        "SEP-2350 step-up must preserve previously granted scopes: {recorded_scopes:?}"
    );

    // 5. Next generation succeeds on tools/call with the escalated token.
    let third = library
        .prepare_supervised_generation(supervisor.clone(), Default::default())
        .await
        .unwrap();
    let (_, third_registry) = pi_plugin::RegistriesBuilder::new()
        .register_plugins(vec![third.plugin.clone()])
        .unwrap();
    second
        .plugin
        .session_shutdown(
            &session_ctx,
            &pi_plugin::SessionShutdownEvent {
                reason: pi_plugin::SessionShutdownReason::Reload,
                target_session_file: None,
            },
        )
        .await
        .unwrap();
    drop(second.readiness_watch);
    third
        .plugin
        .session_start(
            &session_ctx,
            &pi_plugin::SessionStartEvent {
                reason: pi_plugin::SessionStartReason::Reload,
                previous_session_file: None,
            },
        )
        .await
        .unwrap();
    let (updates, _) = pi_plugin::ToolUpdateSink::channel();
    let ok = third_registry
        .tool("mcp__account__write_item")
        .unwrap()
        .execute(
            pi_plugin::ToolContext::standalone(
                directory.path().into(),
                pi_core::AbortHandle::new().1,
            ),
            "call-2".into(),
            Arc::from(serde_json::value::to_raw_value(&json!({})).unwrap()),
            updates,
        )
        .await
        .unwrap();
    assert!(!ok.is_error);

    supervisor.close().await.unwrap();
    server.abort();
}
