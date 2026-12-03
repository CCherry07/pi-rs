//! Product-path MCP client adapter for the official `@modelcontextprotocol/conformance` suite.
//!
//! Invoked by `conformance/mcp-conformance/run.mjs` with `<server-url>` as the final argument,
//! the scenario name in `MCP_CONFORMANCE_SCENARIO`, optional scenario metadata in
//! `MCP_CONFORMANCE_CONTEXT`, and the report path in `PI_MCP_CONFORMANCE_REPORT`.
//!
//! Drives the same supervised MCP product path used for an `mcp.json` HTTP server:
//! [`McpLibrary::prepare_supervised_generation`] connects, discovers tools, and publishes an
//! immutable generation; `/mcp login` runs [`McpLibrary::login`] against an in-memory credential
//! store and loopback OAuth callback listener with a simulated HTTP browser redirect.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use pi_core::{AbortHandle, AbortSignal, ContentBlock, PluginId, ToolResult};
use pi_plugin::{
    CommandContext, CommandOutcome, FrozenRegistries, ModelsContextAccess, NoticeLevel, Plugin,
    PluginContextEpoch, PluginContextError, PluginContextReplacement, PluginContextResult,
    PluginContextScope, PresentationMode, RegistriesBuilder, SessionContextAccess,
    SessionExecutionOrigin, SessionIdentity, SessionPluginContext, SessionShutdownEvent,
    SessionShutdownReason, SessionStartEvent, SessionStartReason, ToolContext, ToolUpdateSink,
    UiContextAccess, UiDialogRequest, UiDialogResponse,
};
use pi_plugin_mcp::{
    McpClientAuth, McpGenerationReadiness, McpLibrary, McpOAuthCredentialStore, McpOAuthError,
    McpOAuthHost, McpOAuthLoginRequest, McpOAuthPrompt, McpOAuthRedirect, McpServerReadiness,
    McpSupervisor,
};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use url::Url;

/// Matches `legacy/pi/packages/coding-agent/test/mcp-conformance/client.ts`:
/// `auth/scope-retry-limit` verifies that a client stops retrying after three sign-ins.
const MAX_SIGN_INS: usize = 3;
const REQUEST_TIMEOUT_SECONDS: u64 = 20;
const SERVER_NAME: &str = "conformance";

#[derive(Debug, Default, Deserialize)]
struct ConformanceContext {
    #[serde(default)]
    client_id: Option<String>,
    #[serde(default)]
    client_secret: Option<String>,
}

#[derive(Debug, Serialize)]
struct ClientReport {
    success: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

struct PlannedCall {
    name: &'static str,
    arguments: Value,
}

fn log(message: impl AsRef<str>) {
    eprintln!("[pi-conformance] {}", message.as_ref());
}

fn read_context() -> Result<ConformanceContext, String> {
    let Some(raw) = std::env::var("MCP_CONFORMANCE_CONTEXT")
        .ok()
        .filter(|value| !value.is_empty())
    else {
        return Ok(ConformanceContext::default());
    };
    let value: Value = serde_json::from_str(&raw)
        .map_err(|error| format!("Invalid MCP_CONFORMANCE_CONTEXT JSON: {error}"))?;
    if !value.is_object() {
        return Err("MCP_CONFORMANCE_CONTEXT is not an object".into());
    }
    serde_json::from_value(value)
        .map_err(|error| format!("Invalid MCP_CONFORMANCE_CONTEXT payload: {error}"))
}

fn is_loopback_host(url: &Url) -> bool {
    matches!(
        url.host_str(),
        Some("localhost" | "127.0.0.1" | "[::1]" | "::1")
    )
}

async fn visit_authorization_url(authorization_url: &str) -> Result<(), McpOAuthError> {
    let parsed = Url::parse(authorization_url)
        .map_err(|_| McpOAuthError::Failed("Invalid authorization URL".into()))?;
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(REQUEST_TIMEOUT_SECONDS))
        .build()
        .map_err(|error| McpOAuthError::Failed(format!("HTTP client init failed: {error}")))?;
    let response =
        client.get(parsed.clone()).send().await.map_err(|error| {
            McpOAuthError::Failed(format!("Authorization request failed: {error}"))
        })?;
    let location = response
        .headers()
        .get(reqwest::header::LOCATION)
        .and_then(|value| value.to_str().ok())
        .ok_or_else(|| {
            McpOAuthError::Failed(format!(
                "Authorization endpoint answered {} without a redirect",
                response.status()
            ))
        })?;
    let callback = parsed.join(location).map_err(|error| {
        McpOAuthError::Failed(format!("Invalid authorization redirect URL: {error}"))
    })?;
    if callback.scheme() != "http" || !is_loopback_host(&callback) {
        return Err(McpOAuthError::Failed(format!(
            "Authorization endpoint redirected to {}, not to the loopback callback",
            callback.origin().ascii_serialization()
        )));
    }
    log(format!(
        "delivering authorization response to {}{}",
        callback.origin().ascii_serialization(),
        callback.path()
    ));
    let callback_response = client
        .get(callback)
        .send()
        .await
        .map_err(|error| McpOAuthError::Failed(format!("Callback delivery failed: {error}")))?;
    let _ = callback_response.text().await;
    Ok(())
}

struct SimulatedOAuthHost;

#[async_trait]
impl McpOAuthHost for SimulatedOAuthHost {
    async fn sign_in(
        &self,
        request: McpOAuthLoginRequest,
        prompt: Arc<dyn McpOAuthPrompt>,
        signal: AbortSignal,
    ) -> Result<(), McpOAuthError> {
        let (redirect_url, listener) =
            bind_callback(request.callback_url(), request.callback_port()).await?;
        let (mut flow, redirect) = request.start(&redirect_url, signal.clone()).await?;
        validate_browser_url(&redirect.authorization_url)?;
        if let Ok(parsed) = Url::parse(&redirect.authorization_url) {
            log(format!(
                "authorization URL: {}{}",
                parsed.origin().ascii_serialization(),
                parsed.path()
            ));
        }
        prompt
            .show_authorization_url(&redirect.authorization_url)
            .map_err(McpOAuthError::Failed)?;

        let auth_url = redirect.authorization_url.clone();
        let browser = async move {
            match visit_authorization_url(&auth_url).await {
                Ok(()) => std::future::pending::<Result<String, McpOAuthError>>().await,
                Err(error) => Err(error),
            }
        };

        let response = tokio::select! {
            biased;
            () = signal.wait() => return Err(McpOAuthError::Cancelled),
            callback = receive_callback(listener, &redirect) => callback?,
            failed = browser => failed?,
            pasted = prompt.redirect_url(signal.clone()) => pasted
                .map_err(McpOAuthError::Failed)?
                .ok_or(McpOAuthError::Cancelled)?,
        };
        flow.complete_redirect_url(response.trim(), signal).await
    }
}

fn validate_browser_url(value: &str) -> Result<(), McpOAuthError> {
    let valid = Url::parse(value).ok().is_some_and(|url| {
        matches!(url.scheme(), "http" | "https")
            && url.has_host()
            && url.username().is_empty()
            && url.password().is_none()
    });
    if valid {
        Ok(())
    } else {
        Err(McpOAuthError::Failed(
            "Authorization endpoint must be an HTTP(S) browser URL without userinfo".into(),
        ))
    }
}

async fn bind_callback(
    configured: Option<&str>,
    port: Option<u16>,
) -> Result<(String, Option<TcpListener>), McpOAuthError> {
    let default_url = format!("http://127.0.0.1:{}/callback", port.unwrap_or(0));
    let mut redirect = Url::parse(configured.unwrap_or(&default_url))
        .map_err(|_| McpOAuthError::Failed("Invalid OAuth callback URL".into()))?;
    let ip = match redirect.host() {
        Some(url::Host::Domain("localhost")) => {
            Some(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST))
        }
        Some(url::Host::Ipv4(ip)) if ip.is_loopback() => Some(ip.into()),
        Some(url::Host::Ipv6(ip)) if ip.is_loopback() => Some(ip.into()),
        _ => None,
    };
    let Some(ip) = ip.filter(|_| redirect.scheme() == "http") else {
        return Ok((redirect.into(), None));
    };
    let listener = TcpListener::bind((ip, redirect.port_or_known_default().unwrap_or(0)))
        .await
        .map_err(|error| {
            McpOAuthError::Failed(format!("Could not bind loopback callback: {error}"))
        })?;
    let bound_port = listener
        .local_addr()
        .map_err(|_| McpOAuthError::Failed("Could not inspect callback listener".into()))?
        .port();
    redirect
        .set_port(Some(bound_port))
        .map_err(|_| McpOAuthError::Failed("Invalid callback port".into()))?;
    Ok((redirect.into(), Some(listener)))
}

async fn receive_callback(
    listener: Option<TcpListener>,
    redirect: &McpOAuthRedirect,
) -> Result<String, McpOAuthError> {
    let Some(listener) = listener else {
        return std::future::pending().await;
    };
    loop {
        let (mut stream, _) = listener.accept().await.map_err(|_| {
            McpOAuthError::Failed("OAuth callback listener failed; retry login".into())
        })?;
        let response = tokio::time::timeout(Duration::from_secs(2), async {
            let mut bytes = Vec::new();
            let mut buffer = [0; 1024];
            loop {
                let count = stream.read(&mut buffer).await.ok()?;
                if count == 0 {
                    return None;
                }
                bytes.extend_from_slice(&buffer[..count]);
                if bytes.len() > 8192 {
                    return None;
                }
                if bytes.windows(4).any(|part| part == b"\r\n\r\n") {
                    break;
                }
            }
            let valid = callback_target(&bytes, redirect);
            let (status, message) = if valid.is_some() {
                (
                    "200 OK",
                    "Authorization callback received. Return to Pi for final status.",
                )
            } else {
                (
                    "400 Bad Request",
                    "Invalid callback. Return to the authorization browser tab.",
                )
            };
            let reply = format!(
                "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nCache-Control: no-store\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{message}",
                message.len()
            );
            let _ = stream.write_all(reply.as_bytes()).await;
            let _ = stream.shutdown().await;
            valid
        })
        .await;
        if let Ok(Some(callback)) = response {
            return Ok(callback);
        }
    }
}

fn callback_target(request: &[u8], redirect: &McpOAuthRedirect) -> Option<String> {
    let line = std::str::from_utf8(request).ok()?.lines().next()?;
    let mut parts = line.split_whitespace();
    if parts.next()? != "GET" {
        return None;
    }
    let target = parts.next()?;
    if !target.starts_with('/') || target.starts_with("//") || target.contains('#') {
        return None;
    }
    let expected = Url::parse(&redirect.redirect_url).ok()?;
    let received = expected.join(target).ok()?;
    if received.origin() != expected.origin()
        || received.path() != expected.path()
        || received
            .query_pairs()
            .filter(|(key, _)| key == "state")
            .map(|(_, value)| value.into_owned())
            .collect::<Vec<_>>()
            != [redirect.state.clone()]
    {
        return None;
    }
    Some(received.into())
}

struct ActiveGeneration {
    number: u64,
    plugin: Arc<dyn Plugin>,
    registry: FrozenRegistries,
    readiness_watch: Option<McpGenerationReadiness>,
    server_readiness: BTreeMap<String, McpServerReadiness>,
    epoch: PluginContextEpoch,
}

struct HarnessAccess {
    cwd: PathBuf,
    library: McpLibrary,
    supervisor: McpSupervisor,
    active_tools: Mutex<Vec<String>>,
    generation: tokio::sync::Mutex<Option<ActiveGeneration>>,
    next_generation: std::sync::atomic::AtomicU64,
}

impl HarnessAccess {
    fn new(cwd: PathBuf, library: McpLibrary, supervisor: McpSupervisor) -> Arc<Self> {
        Arc::new(Self {
            cwd,
            library,
            supervisor,
            active_tools: Mutex::new(Vec::new()),
            generation: tokio::sync::Mutex::new(None),
            next_generation: std::sync::atomic::AtomicU64::new(1),
        })
    }

    fn session_context(&self, generation: u64, epoch: &PluginContextEpoch) -> SessionPluginContext {
        let parts = epoch.context();
        let mut context = SessionPluginContext::unavailable_for_testing(
            PluginId::new("mcp"),
            generation,
            SessionIdentity {
                id: "conformance".into(),
                path: self.cwd.join("session.jsonl"),
                cwd: self.cwd.clone(),
                parent_session_id: None,
            },
        );
        context.session = parts.session;
        context.models = parts.models;
        context.ui = parts.ui;
        context
    }

    async fn shutdown(&self) {
        if let Some(active) = self.generation.lock().await.take() {
            let ctx = self.session_context(active.number, &active.epoch);
            active.epoch.retire();
            let _ = active
                .plugin
                .session_shutdown(
                    &ctx,
                    &SessionShutdownEvent {
                        reason: SessionShutdownReason::Quit,
                        target_session_file: None,
                    },
                )
                .await;
            drop(active.readiness_watch);
        }
        let _ = self.supervisor.close().await;
    }

    async fn run_mcp_login(self: &Arc<Self>, sign_in_index: usize) -> Result<(), String> {
        let (command, epoch) = {
            let guard = self.generation.lock().await;
            let active = guard.as_ref().ok_or("No active MCP generation")?;
            let command = active
                .registry
                .command("mcp")
                .ok_or("MCP command is not registered")?;
            (command, active.epoch.clone())
        };
        log(format!("sign-in {sign_in_index}"));
        let context = CommandContext::with_plugin_context(
            self.cwd.clone(),
            AbortHandle::new().1,
            epoch.command_context(),
        );
        match command
            .execute(context, format!("login {SERVER_NAME}"))
            .await
        {
            Ok(CommandOutcome::Handled | _) => Ok(()),
            Err(error) => {
                let text = error.to_string();
                let still_needs_auth = {
                    let guard = self.generation.lock().await;
                    guard
                        .as_ref()
                        .and_then(|active| active.server_readiness.get(SERVER_NAME))
                        .is_some_and(|state| matches!(state, McpServerReadiness::NeedsAuth(_)))
                };
                if text.contains("Signed in, but ") && still_needs_auth {
                    Ok(())
                } else {
                    Err(text)
                }
            }
        }
    }
}

#[async_trait]
impl SessionContextAccess for HarnessAccess {
    fn execution_origin(&self) -> PluginContextResult<SessionExecutionOrigin> {
        Ok(SessionExecutionOrigin::User)
    }

    fn active_tools(&self) -> PluginContextResult<Vec<String>> {
        Ok(self.active_tools.lock().unwrap().clone())
    }

    fn tool_reaches_tools(&self, _name: &str) -> PluginContextResult<bool> {
        Ok(false)
    }

    fn set_active_tools(&self, tools: Vec<String>) -> PluginContextResult<()> {
        *self.active_tools.lock().unwrap() = tools;
        Ok(())
    }

    async fn reload(
        &self,
        scope: PluginContextScope,
    ) -> PluginContextResult<PluginContextReplacement> {
        // Reconstruct an Arc view via a second cloneable handle is avoided by storing an Arc-backed wrapper;
        // see `ReloadableHarness` below.
        let _ = scope;
        Err(PluginContextError::Failed(
            "reload must be invoked through ReloadableHarness".into(),
        ))
    }
}

impl ModelsContextAccess for HarnessAccess {}

#[async_trait]
impl UiContextAccess for HarnessAccess {
    fn mode(&self) -> PluginContextResult<PresentationMode> {
        Ok(PresentationMode::Tui)
    }

    fn has_ui(&self) -> PluginContextResult<bool> {
        Ok(true)
    }

    fn ui_notify(&self, _level: NoticeLevel, message: String) -> PluginContextResult<()> {
        log(format!("ui: {message}"));
        Ok(())
    }

    async fn ui_dialog(
        &self,
        request: UiDialogRequest,
        _timeout_ms: Option<u64>,
    ) -> PluginContextResult<Option<UiDialogResponse>> {
        match request {
            UiDialogRequest::Input { .. } => {
                // Wait while the loopback callback completes; cancelled automatically once the
                // callback finishes or the simulated browser fails.
                std::future::pending::<()>().await;
                Ok(Some(UiDialogResponse::Cancelled))
            }
            _ => Ok(Some(UiDialogResponse::Cancelled)),
        }
    }
}

#[derive(Clone)]
struct ReloadableHarness(Arc<HarnessAccess>);

#[async_trait]
impl SessionContextAccess for ReloadableHarness {
    fn execution_origin(&self) -> PluginContextResult<SessionExecutionOrigin> {
        self.0.execution_origin()
    }

    fn active_tools(&self) -> PluginContextResult<Vec<String>> {
        self.0.active_tools()
    }

    fn tool_reaches_tools(&self, name: &str) -> PluginContextResult<bool> {
        self.0.tool_reaches_tools(name)
    }

    fn set_active_tools(&self, tools: Vec<String>) -> PluginContextResult<()> {
        self.0.set_active_tools(tools)
    }

    async fn reload(
        &self,
        scope: PluginContextScope,
    ) -> PluginContextResult<PluginContextReplacement> {
        let epoch = self
            .0
            .prepare_and_activate_with_reloadable(self.clone(), SessionStartReason::Reload)
            .await
            .map_err(PluginContextError::Failed)?;
        Ok(PluginContextReplacement {
            cancelled: false,
            context: Some(epoch.handle(scope)),
        })
    }
}

impl ModelsContextAccess for ReloadableHarness {}

#[async_trait]
impl UiContextAccess for ReloadableHarness {
    fn mode(&self) -> PluginContextResult<PresentationMode> {
        self.0.mode()
    }

    fn has_ui(&self) -> PluginContextResult<bool> {
        self.0.has_ui()
    }

    fn ui_notify(&self, level: NoticeLevel, message: String) -> PluginContextResult<()> {
        self.0.ui_notify(level, message)
    }

    async fn ui_dialog(
        &self,
        request: UiDialogRequest,
        timeout_ms: Option<u64>,
    ) -> PluginContextResult<Option<UiDialogResponse>> {
        self.0.ui_dialog(request, timeout_ms).await
    }
}

impl HarnessAccess {
    async fn prepare_and_activate_with_reloadable(
        &self,
        reloadable: ReloadableHarness,
        reason: SessionStartReason,
    ) -> Result<PluginContextEpoch, String> {
        let prepared = self
            .library
            .prepare_supervised_generation(self.supervisor.clone(), BTreeMap::new())
            .await?;
        let (_, registry) = RegistriesBuilder::new()
            .register_plugins(vec![prepared.plugin.clone()])
            .map_err(|error| error.to_string())?;
        let number = self
            .next_generation
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        let epoch = PluginContextEpoch::new(Arc::new(reloadable));
        let start_ctx = self.session_context(number, &epoch);

        let mut guard = self.generation.lock().await;
        if let Some(previous) = guard.take() {
            let old_ctx = self.session_context(previous.number, &previous.epoch);
            previous.epoch.retire();
            let _ = previous
                .plugin
                .session_shutdown(
                    &old_ctx,
                    &SessionShutdownEvent {
                        reason: SessionShutdownReason::Reload,
                        target_session_file: None,
                    },
                )
                .await;
            drop(previous.readiness_watch);
        }

        let tool_names = registry
            .all_tool_specs()
            .into_iter()
            .map(|spec| spec.name)
            .collect::<Vec<_>>();
        *self.active_tools.lock().unwrap() = tool_names;

        prepared
            .plugin
            .session_start(
                &start_ctx,
                &SessionStartEvent {
                    reason,
                    previous_session_file: None,
                },
            )
            .await
            .map_err(|error| error.to_string())?;

        *guard = Some(ActiveGeneration {
            number,
            plugin: prepared.plugin,
            registry,
            readiness_watch: prepared.readiness_watch,
            server_readiness: prepared.server_readiness,
            epoch: epoch.clone(),
        });
        Ok(epoch)
    }
}

fn remote_tools_listed(registry: &FrozenRegistries) -> Vec<(String, String, Arc<RawValue>)> {
    let prefix = format!("{SERVER_NAME}/");
    registry
        .all_tool_specs()
        .into_iter()
        .filter_map(|spec| {
            let remote = spec.label.strip_prefix(&prefix)?.to_owned();
            Some((remote, spec.name, spec.parameters))
        })
        .collect()
}

fn planned_calls(scenario: &str, registry: &FrozenRegistries) -> Result<Vec<PlannedCall>, String> {
    if scenario.starts_with("auth/") {
        return Ok(vec![PlannedCall {
            name: "test-tool",
            arguments: json!({}),
        }]);
    }
    match scenario {
        "initialize" => Ok(Vec::new()),
        "tools_call" => Ok(vec![PlannedCall {
            name: "add_numbers",
            arguments: json!({ "a": 2, "b": 3 }),
        }]),
        "sse-retry" => Ok(vec![PlannedCall {
            name: "test_reconnection",
            arguments: json!({}),
        }]),
        "elicitation-sep1034-client-defaults" => Ok(vec![PlannedCall {
            name: "test_client_elicitation_defaults",
            arguments: json!({}),
        }]),
        "json-schema-2020-12-preservation" => {
            let listed = remote_tools_listed(registry);
            let (_, _, parameters) = listed
                .into_iter()
                .find(|(remote, _, _)| remote == "json_schema_2020_12_tool")
                .ok_or_else(|| "json_schema_2020_12_tool was not listed".to_string())?;
            let schema: Value = serde_json::from_str(parameters.get())
                .map_err(|error| format!("Invalid listed inputSchema JSON: {error}"))?;
            Ok(vec![PlannedCall {
                name: "json_schema_echo",
                arguments: json!({ "schema": schema }),
            }])
        }
        other => Err(format!("Unknown scenario {other}")),
    }
}

async fn ensure_connected_with_sign_in(
    harness: &Arc<HarnessAccess>,
    sign_ins: &mut usize,
) -> Result<(), String> {
    loop {
        let readiness = {
            let guard = harness.generation.lock().await;
            let active = guard.as_ref().ok_or("No active MCP generation")?;
            active.server_readiness.get(SERVER_NAME).cloned()
        };
        match readiness {
            Some(McpServerReadiness::Ready | McpServerReadiness::ReadyWithRefreshError(_)) => {
                return Ok(());
            }
            Some(McpServerReadiness::NeedsAuth(_)) => {
                if *sign_ins >= MAX_SIGN_INS {
                    return Err(format!("Still requires sign-in after {sign_ins} sign-ins"));
                }
                *sign_ins += 1;
                harness.run_mcp_login(*sign_ins).await?;
            }
            Some(McpServerReadiness::Failed(error)) => return Err(error.to_string()),
            Some(other) => {
                return Err(format!(
                    "MCP server {SERVER_NAME} entered unexpected state {:?}",
                    other.state()
                ));
            }
            None => {
                return Err(format!(
                    "MCP server {SERVER_NAME} is missing from readiness"
                ));
            }
        }
    }
}

async fn call_tool_with_sign_in(
    harness: &Arc<HarnessAccess>,
    reloadable: &ReloadableHarness,
    sign_ins: &mut usize,
    call: &PlannedCall,
) -> Result<ToolResult, String> {
    loop {
        ensure_connected_with_sign_in(harness, sign_ins).await?;
        let tool = {
            let guard = harness.generation.lock().await;
            let active = guard.as_ref().ok_or("No active MCP generation")?;
            let (_, registered_name, _) = remote_tools_listed(&active.registry)
                .into_iter()
                .find(|(remote, _, _)| remote == call.name)
                .ok_or_else(|| format!("Tool {} was not listed", call.name))?;
            active
                .registry
                .tool(&registered_name)
                .ok_or_else(|| format!("Registered tool {registered_name} is missing"))?
        };
        let raw_args: Arc<RawValue> = Arc::from(
            serde_json::value::to_raw_value(&call.arguments)
                .map_err(|error| format!("Invalid tool arguments: {error}"))?,
        );
        let (updates, _) = ToolUpdateSink::channel();
        let result = tool
            .execute(
                ToolContext::standalone(harness.cwd.clone(), AbortHandle::new().1),
                format!("conformance-{}", call.name).into(),
                raw_args,
                updates,
            )
            .await;

        match result {
            Ok(output) => {
                log(format!("{}: {:?}", call.name, output.content));
                if output.is_error {
                    let text = output
                        .content
                        .iter()
                        .filter_map(|block| match block {
                            ContentBlock::Text(text) => Some(text.text.as_str()),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join("\n");
                    return Err(format!("Tool {} failed: {text}", call.name));
                }
                return Ok(output);
            }
            Err(error) => {
                let changed = {
                    let guard = harness.generation.lock().await;
                    guard
                        .as_ref()
                        .and_then(|active| active.readiness_watch.as_ref())
                        .is_some_and(McpGenerationReadiness::changed)
                };
                if !changed {
                    return Err(error.to_string());
                }
                harness
                    .prepare_and_activate_with_reloadable(
                        reloadable.clone(),
                        SessionStartReason::Reload,
                    )
                    .await?;
                let needs_auth = {
                    let guard = harness.generation.lock().await;
                    guard
                        .as_ref()
                        .and_then(|active| active.server_readiness.get(SERVER_NAME))
                        .is_some_and(|state| matches!(state, McpServerReadiness::NeedsAuth(_)))
                };
                if !needs_auth {
                    return Err(error.to_string());
                }
                if *sign_ins >= MAX_SIGN_INS {
                    return Err(format!("Still requires sign-in after {sign_ins} sign-ins"));
                }
                *sign_ins += 1;
                harness.run_mcp_login(*sign_ins).await?;
            }
        }
    }
}

fn write_mcp_config(
    agent_dir: &Path,
    server_url: &str,
    context: &ConformanceContext,
) -> Result<(), String> {
    let mut server = serde_json::Map::new();
    server.insert("url".into(), json!(server_url));
    server.insert("exposure".into(), json!("direct"));
    server.insert("timeout".into(), json!(REQUEST_TIMEOUT_SECONDS));
    if let Some(client_id) = &context.client_id {
        let mut oauth = serde_json::Map::new();
        oauth.insert("clientId".into(), json!(client_id));
        if let Some(client_secret) = &context.client_secret {
            oauth.insert("clientSecret".into(), json!(client_secret));
        }
        server.insert("oauth".into(), Value::Object(oauth));
    }
    let document = json!({
        "version": 1,
        "mcpServers": {
            SERVER_NAME: Value::Object(server),
        },
    });
    fs::write(
        agent_dir.join("mcp.json"),
        serde_json::to_vec_pretty(&document).map_err(|error| error.to_string())?,
    )
    .map_err(|error| format!("Could not write mcp.json: {error}"))
}

async fn run(server_url: &str, scenario: &str) -> Result<(), String> {
    if rustls::crypto::CryptoProvider::get_default().is_none() {
        let _ = rustls::crypto::ring::default_provider().install_default();
    }
    let context = read_context()?;
    let temp = tempfile::tempdir().map_err(|error| format!("Tempdir failed: {error}"))?;
    let agent_dir = temp.path().join("agent");
    let cwd = temp.path().join("workspace");
    fs::create_dir_all(&agent_dir).map_err(|error| error.to_string())?;
    fs::create_dir_all(&cwd).map_err(|error| error.to_string())?;
    write_mcp_config(&agent_dir, server_url, &context)?;

    let store = McpOAuthCredentialStore::memory();
    let library = McpLibrary::new(&agent_dir, Some(&cwd), false)
        .with_client_auth(McpClientAuth::default().with_oauth_store(store))
        .with_oauth_host(Arc::new(SimulatedOAuthHost));
    let supervisor = McpSupervisor::new();
    let harness = HarnessAccess::new(cwd, library, supervisor);
    let reloadable = ReloadableHarness(harness.clone());

    let outcome = async {
        let mut sign_ins = 0;
        harness
            .prepare_and_activate_with_reloadable(reloadable.clone(), SessionStartReason::Startup)
            .await?;
        ensure_connected_with_sign_in(&harness, &mut sign_ins).await?;

        let calls = {
            let guard = harness.generation.lock().await;
            let active = guard.as_ref().ok_or("No active MCP generation")?;
            let tools = remote_tools_listed(&active.registry)
                .into_iter()
                .map(|(remote, _, _)| remote)
                .collect::<Vec<_>>();
            log(format!(
                "connected, tools: {}",
                if tools.is_empty() {
                    "(none)".to_string()
                } else {
                    tools.join(", ")
                }
            ));
            planned_calls(scenario, &active.registry)?
        };

        for call in &calls {
            call_tool_with_sign_in(&harness, &reloadable, &mut sign_ins, call).await?;
        }
        Ok(())
    }
    .await;

    harness.shutdown().await;
    outcome
}

#[tokio::main]
async fn main() {
    let args = std::env::args().collect::<Vec<_>>();
    let server_url = args.last().cloned().filter(|_| args.len() >= 2);
    let scenario = std::env::var("MCP_CONFORMANCE_SCENARIO")
        .ok()
        .filter(|value| !value.is_empty());
    let report_path = std::env::var("PI_MCP_CONFORMANCE_REPORT")
        .ok()
        .filter(|value| !value.is_empty());

    let report = match (server_url, scenario) {
        (Some(server_url), Some(scenario)) => match run(&server_url, &scenario).await {
            Ok(()) => ClientReport {
                success: true,
                error: None,
            },
            Err(error) => ClientReport {
                success: false,
                error: Some(error),
            },
        },
        _ => ClientReport {
            success: false,
            error: Some(
                "Usage: MCP_CONFORMANCE_SCENARIO=<scenario> mcp_conformance_client <server-url>"
                    .into(),
            ),
        },
    };

    if let Some(error) = &report.error {
        log(format!("error: {error}"));
    }
    if let Some(path) = report_path
        && let Ok(serialized) = serde_json::to_string_pretty(&report)
    {
        let _ = fs::write(path, format!("{serialized}\n"));
    }
    std::process::exit(if report.success { 0 } else { 1 });
}
