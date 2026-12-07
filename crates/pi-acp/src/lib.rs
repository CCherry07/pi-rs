#![forbid(unsafe_code)]

//! ACP stable-v1 frontend for Pi sessions.
//!
//! The adapter owns ACP connection/session policy and delegates durable
//! conversation state to [`pi_session`]. Per-session MCP servers are adapted
//! through [`pi_plugin_mcp`] and injected with a transient generation overlay.

mod permissions;

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use agent_client_protocol::schema::{ProtocolVersion, v1 as acp};
use agent_client_protocol::{
    Agent, ConnectTo, ConnectionTo, Responder, Stdio, on_receive_notification, on_receive_request,
};
use pi_agent::AgentLoopStop;
use pi_core::{
    AgentEvent, ContentBlock as PiContentBlock, Message, ModelId, ProviderId, StreamEvent,
    TextContent as PiTextContent, ThinkingLevel, UserMessage,
};
use pi_plugin_mcp::{
    McpClientAuth, McpError, McpOAuthCredentialStore, McpServerConfig, McpToolSet,
};
use pi_session::{
    AgentSessionEvent, InMemorySessionRepository, MultiSessionManager, PiSession, SessionEntry,
    SessionGenerationOverlay, SessionHeader, SessionRepository, SessionSource,
};
use pi_utils::time::unix_timestamp_ms as now_ms;
use serde_json::{Value, value::RawValue};
use tokio::sync::Mutex;

use permissions::{PendingPermission, PermissionGate};

#[cfg(test)]
mod mcp_auth_tests;

const MODEL_CONFIG_ID: &str = "model";
const THINKING_CONFIG_ID: &str = "thought_level";
const LIST_PAGE_SIZE: usize = 100;

/// Process-level ACP configuration.
#[derive(Clone)]
pub struct AcpOptions {
    pub session_repository: Arc<dyn SessionRepository>,
    pub agent_name: String,
    pub agent_version: String,
    /// Request permission for every tool call in an ACP prompt when set.
    /// Disabled by default; project trust is independent of tool authorization.
    pub tool_permission_timeout: Option<Duration>,
    /// Optional host-owned OAuth store. ACP never discovers local MCP configuration
    /// or starts browser authorization; only exact name/URL credentials are reused.
    pub mcp_oauth_store: Option<McpOAuthCredentialStore>,
}

impl std::fmt::Debug for AcpOptions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AcpOptions")
            .field("agent_name", &self.agent_name)
            .field("agent_version", &self.agent_version)
            .field("tool_permission_timeout", &self.tool_permission_timeout)
            .field("has_mcp_oauth_store", &self.mcp_oauth_store.is_some())
            .finish()
    }
}

impl Default for AcpOptions {
    fn default() -> Self {
        Self::in_memory()
    }
}

impl AcpOptions {
    pub fn new(session_repository: Arc<dyn SessionRepository>) -> Self {
        Self {
            session_repository,
            agent_name: "pi-rs".to_string(),
            agent_version: env!("CARGO_PKG_VERSION").to_string(),
            tool_permission_timeout: None,
            mcp_oauth_store: None,
        }
    }

    pub fn in_memory() -> Self {
        Self::new(Arc::new(InMemorySessionRepository::new()))
    }

    pub fn mcp_oauth_store(mut self, store: McpOAuthCredentialStore) -> Self {
        self.mcp_oauth_store = Some(store);
        self
    }

    pub fn agent_name(mut self, name: impl Into<String>) -> Self {
        self.agent_name = name.into();
        self
    }

    pub fn agent_version(mut self, version: impl Into<String>) -> Self {
        self.agent_version = version.into();
        self
    }

    /// Enable per-call permission requests. Only an explicit allow-once response
    /// received before this deadline permits execution; decisions are not cached.
    pub fn request_tool_permissions(mut self, timeout: Duration) -> Self {
        self.tool_permission_timeout = Some(timeout);
        self
    }
}

/// Errors returned while serving an ACP connection.
#[derive(Debug, thiserror::Error)]
pub enum AcpError {
    #[error("ACP connection failed: {0}")]
    Protocol(#[from] agent_client_protocol::Error),
    #[error("ACP session cleanup failed: {0}")]
    Cleanup(String),
}

/// ACP server backed by a protocol-neutral Pi multi-session manager.
#[derive(Clone)]
pub struct AcpServer {
    state: Arc<AcpState>,
}

impl AcpServer {
    pub fn new(manager: MultiSessionManager, options: AcpOptions) -> Self {
        Self {
            state: Arc::new(AcpState {
                manager,
                options,
                sessions: Mutex::new(HashMap::new()),
            }),
        }
    }

    /// Serves one ACP connection over an arbitrary SDK transport.
    pub async fn serve(self, transport: impl ConnectTo<Agent>) -> Result<(), AcpError> {
        let state = Arc::clone(&self.state);
        let initialize = Arc::clone(&state);
        let create = Arc::clone(&state);
        let load = Arc::clone(&state);
        let resume = Arc::clone(&state);
        let list = Arc::clone(&state);
        let close = Arc::clone(&state);
        let configure = Arc::clone(&state);
        let prompt = Arc::clone(&state);
        let cancel = Arc::clone(&state);

        let result = Agent
            .builder()
            .name(&state.options.agent_name)
            .on_receive_request(
                async move |request: acp::InitializeRequest, responder, _connection| {
                    responder.respond(initialize.initialize(request))
                },
                on_receive_request!(),
            )
            .on_receive_request(
                async move |request: acp::NewSessionRequest, responder, _connection| {
                    responder.respond_with_result(create.new_session(request).await)
                },
                on_receive_request!(),
            )
            .on_receive_request(
                async move |request: acp::LoadSessionRequest, responder, connection| {
                    responder.respond_with_result(load.load_session(request, &connection).await)
                },
                on_receive_request!(),
            )
            .on_receive_request(
                async move |request: acp::ResumeSessionRequest, responder, _connection| {
                    responder.respond_with_result(resume.resume_session(request).await)
                },
                on_receive_request!(),
            )
            .on_receive_request(
                async move |request: acp::ListSessionsRequest, responder, _connection| {
                    responder.respond_with_result(list.list_sessions(request).await)
                },
                on_receive_request!(),
            )
            .on_receive_request(
                async move |request: acp::CloseSessionRequest, responder, _connection| {
                    responder.respond_with_result(close.close_session(request).await)
                },
                on_receive_request!(),
            )
            .on_receive_request(
                async move |request: acp::SetSessionConfigOptionRequest, responder, _connection| {
                    responder.respond_with_result(configure.set_config_option(request).await)
                },
                on_receive_request!(),
            )
            .on_receive_request(
                async move |request: acp::PromptRequest, responder, connection| {
                    prompt.spawn_prompt(request, responder, connection)
                },
                on_receive_request!(),
            )
            .on_receive_notification(
                async move |notification: acp::CancelNotification, _connection| {
                    cancel.cancel(notification).await;
                    Ok(())
                },
                on_receive_notification!(),
            )
            .connect_to(transport)
            .await;

        let cleanup = state.shutdown().await;
        result.map_err(AcpError::from)?;
        cleanup
    }
}

/// Serves ACP stable v1 on stdin/stdout until the client disconnects.
pub async fn serve_stdio(
    manager: MultiSessionManager,
    options: AcpOptions,
) -> Result<(), AcpError> {
    let _stdio_mode = BlockingStdioMode::acquire().map_err(|error| {
        AcpError::Protocol(internal_error(format!(
            "failed to configure ACP stdio: {error}"
        )))
    })?;
    AcpServer::new(manager, options).serve(Stdio::new()).await
}

#[cfg(unix)]
struct BlockingStdioMode {
    stdin: rustix::fs::OFlags,
    stdout: rustix::fs::OFlags,
}

#[cfg(unix)]
impl BlockingStdioMode {
    fn acquire() -> std::io::Result<Self> {
        use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};

        let stdin = fcntl_getfl(std::io::stdin())?;
        let stdout = fcntl_getfl(std::io::stdout())?;
        fcntl_setfl(std::io::stdin(), stdin - OFlags::NONBLOCK)?;
        if let Err(error) = fcntl_setfl(std::io::stdout(), stdout - OFlags::NONBLOCK) {
            let _ = fcntl_setfl(std::io::stdin(), stdin);
            return Err(error.into());
        }
        Ok(Self { stdin, stdout })
    }
}

#[cfg(unix)]
impl Drop for BlockingStdioMode {
    fn drop(&mut self) {
        let _ = rustix::fs::fcntl_setfl(std::io::stdin(), self.stdin);
        let _ = rustix::fs::fcntl_setfl(std::io::stdout(), self.stdout);
    }
}

#[cfg(not(unix))]
struct BlockingStdioMode;

#[cfg(not(unix))]
impl BlockingStdioMode {
    fn acquire() -> std::io::Result<Self> {
        Ok(Self)
    }
}

struct AcpState {
    manager: MultiSessionManager,
    options: AcpOptions,
    sessions: Mutex<HashMap<String, Arc<ManagedSession>>>,
}

struct ManagedSession {
    session: PiSession,
    mcp: Option<McpToolSet>,
    prompt_gate: Mutex<()>,
    permission_requests: Mutex<tokio::sync::mpsc::UnboundedReceiver<PendingPermission>>,
}

#[derive(Debug, Clone)]
struct StoredSession {
    id: String,
    created_at: i64,
    cwd: Option<PathBuf>,
    storage_key: String,
}

impl AcpState {
    fn initialize(&self, _request: acp::InitializeRequest) -> acp::InitializeResponse {
        let capabilities = acp::AgentCapabilities::new()
            .load_session(true)
            .prompt_capabilities(
                acp::PromptCapabilities::new()
                    .image(true)
                    .embedded_context(true),
            )
            // HTTP means Streamable HTTP (JSON and SSE responses), not legacy SSE.
            .mcp_capabilities(acp::McpCapabilities::new().http(true))
            .session_capabilities(
                acp::SessionCapabilities::new()
                    .list(acp::SessionListCapabilities::new())
                    .resume(acp::SessionResumeCapabilities::new())
                    .close(acp::SessionCloseCapabilities::new()),
            );
        acp::InitializeResponse::new(ProtocolVersion::V1)
            .agent_capabilities(capabilities)
            .agent_info(acp::Implementation::new(
                self.options.agent_name.clone(),
                self.options.agent_version.clone(),
            ))
    }

    async fn new_session(
        &self,
        request: acp::NewSessionRequest,
    ) -> agent_client_protocol::Result<acp::NewSessionResponse> {
        reject_additional_directories(&request.additional_directories)?;
        let cwd = canonical_session_cwd(&request.cwd)?;
        let (overlay, mcp) = generation_overlay(
            request.mcp_servers,
            &cwd,
            self.options.mcp_oauth_store.as_ref(),
        )
        .await?;
        let (overlay, permission_requests) =
            PermissionGate::attach(overlay, self.options.tool_permission_timeout);
        let session_id = uuid::Uuid::now_v7().to_string();
        let spec = self
            .options
            .session_repository
            .create_backend_spec(&session_id)
            .map_err(internal_error)?;
        let session = match self
            .manager
            .create_session(
                pi_session::CreateSessionOptions::backend_spec(spec)
                    .session_id(session_id)
                    .wire_field("cwd", &cwd)
                    .map_err(internal_error)?
                    .overlay(overlay),
            )
            .await
        {
            Ok(session) => session,
            Err(error) => {
                shutdown_mcp(&mcp).await;
                return Err(internal_error(error));
            }
        };
        let id = session.id();
        let response = acp::NewSessionResponse::new(id.clone())
            .config_options(session_config_options(&session));
        self.sessions.lock().await.insert(
            id,
            Arc::new(ManagedSession {
                session,
                mcp,
                prompt_gate: Mutex::new(()),
                permission_requests: Mutex::new(permission_requests),
            }),
        );
        Ok(response)
    }

    async fn load_session(
        &self,
        request: acp::LoadSessionRequest,
        connection: &ConnectionTo<agent_client_protocol::Client>,
    ) -> agent_client_protocol::Result<acp::LoadSessionResponse> {
        reject_additional_directories(&request.additional_directories)?;
        let session_id = request.session_id.0.to_string();
        let managed = self
            .open_session(&session_id, request.cwd, request.mcp_servers)
            .await?;
        replay_transcript(&managed.session, connection)?;
        Ok(
            acp::LoadSessionResponse::new()
                .config_options(session_config_options(&managed.session)),
        )
    }

    async fn resume_session(
        &self,
        request: acp::ResumeSessionRequest,
    ) -> agent_client_protocol::Result<acp::ResumeSessionResponse> {
        reject_additional_directories(&request.additional_directories)?;
        let session_id = request.session_id.0.to_string();
        let managed = self
            .open_session(&session_id, request.cwd, request.mcp_servers)
            .await?;
        Ok(acp::ResumeSessionResponse::new()
            .config_options(session_config_options(&managed.session)))
    }

    async fn open_session(
        &self,
        session_id: &str,
        cwd: PathBuf,
        mcp_servers: Vec<acp::McpServer>,
    ) -> agent_client_protocol::Result<Arc<ManagedSession>> {
        let cwd = canonical_session_cwd(&cwd)?;
        if let Some(active) = self.sessions.lock().await.get(session_id).cloned() {
            let active_cwd = header_cwd(&active.session.current().history().header());
            if active_cwd.as_deref() != Some(cwd.as_path()) {
                return Err(invalid_params(
                    "session cwd does not match the stored session",
                ));
            }
            if !mcp_servers.is_empty() {
                return Err(invalid_params(
                    "MCP servers cannot be changed while a session is active",
                ));
            }
            return Ok(active);
        }

        let stored = self
            .find_stored_session(session_id)
            .await?
            .ok_or_else(|| invalid_params(format!("unknown session: {session_id}")))?;
        if stored.cwd.as_deref().map(comparable_path) != Some(comparable_path(&cwd)) {
            return Err(invalid_params(
                "session cwd does not match the stored session",
            ));
        }
        let (overlay, mcp) =
            generation_overlay(mcp_servers, &cwd, self.options.mcp_oauth_store.as_ref()).await?;
        let (overlay, permission_requests) =
            PermissionGate::attach(overlay, self.options.tool_permission_timeout);
        let repository = Arc::clone(&self.options.session_repository);
        let locator = stored.storage_key.clone();
        let store = tokio::task::spawn_blocking(move || repository.open(&locator))
            .await
            .map_err(internal_error)?
            .map_err(internal_error)?;
        let session = match self
            .manager
            .open_session(
                SessionSource::Store(store),
                pi_session::OpenSessionOptions {
                    generation_overlay: overlay,
                },
            )
            .await
        {
            Ok(session) => session,
            Err(error) => {
                shutdown_mcp(&mcp).await;
                return Err(internal_error(error));
            }
        };
        let managed = Arc::new(ManagedSession {
            session,
            mcp,
            prompt_gate: Mutex::new(()),
            permission_requests: Mutex::new(permission_requests),
        });
        self.sessions
            .lock()
            .await
            .insert(session_id.to_string(), Arc::clone(&managed));
        Ok(managed)
    }

    async fn list_sessions(
        &self,
        request: acp::ListSessionsRequest,
    ) -> agent_client_protocol::Result<acp::ListSessionsResponse> {
        let cwd = request
            .cwd
            .as_deref()
            .map(canonical_session_cwd)
            .transpose()?;
        let offset = match request.cursor {
            Some(cursor) => cursor
                .parse::<usize>()
                .map_err(|_| invalid_params("invalid session/list cursor"))?,
            None => 0,
        };
        let mut sessions = self.scan_sessions().await?;
        let active = self.sessions.lock().await;
        for managed in active.values() {
            let header = managed.session.current().history().header();
            let id = header.id.clone();
            let storage_key = managed.session.storage_key().unwrap_or_else(|| id.clone());
            sessions.entry(id.clone()).or_insert(StoredSession {
                id,
                created_at: header.created_at,
                cwd: header_cwd(&header),
                storage_key,
            });
        }
        let mut sessions = sessions.into_values().collect::<Vec<_>>();
        sessions.sort_by_key(|stored| std::cmp::Reverse(stored.created_at));
        if let Some(cwd) = cwd {
            let expected = comparable_path(&cwd);
            sessions.retain(|stored| {
                stored.cwd.as_deref().map(comparable_path).as_ref() == Some(&expected)
            });
        }
        let next_offset = offset.saturating_add(LIST_PAGE_SIZE);
        let page = sessions
            .iter()
            .skip(offset)
            .take(LIST_PAGE_SIZE)
            .map(|stored| {
                let title = active
                    .get(&stored.id)
                    .and_then(|managed| managed.session.current().snapshot().name);
                acp::SessionInfo::new(stored.id.clone(), stored.cwd.clone().unwrap_or_default())
                    .title(title)
            })
            .collect::<Vec<_>>();
        let mut response = acp::ListSessionsResponse::new(page);
        if next_offset < sessions.len() {
            response = response.next_cursor(next_offset.to_string());
        }
        Ok(response)
    }

    async fn close_session(
        &self,
        request: acp::CloseSessionRequest,
    ) -> agent_client_protocol::Result<acp::CloseSessionResponse> {
        let session_id = request.session_id.0.to_string();
        let managed = self
            .sessions
            .lock()
            .await
            .remove(&session_id)
            .ok_or_else(|| invalid_params(format!("unknown active session: {session_id}")))?;
        managed.session.abort();
        let close = self.manager.close_session(&managed.session).await;
        let mcp_close = if let Some(mcp) = &managed.mcp {
            mcp.shutdown().await.map_err(|error| error.to_string())
        } else {
            Ok(())
        };
        if let Err(error) = close {
            return Err(internal_error(match mcp_close {
                Ok(()) => error.to_string(),
                Err(mcp_error) => format!("{error}; MCP cleanup also failed: {mcp_error}"),
            }));
        }
        mcp_close.map_err(internal_error)?;
        Ok(acp::CloseSessionResponse::new())
    }

    async fn set_config_option(
        &self,
        request: acp::SetSessionConfigOptionRequest,
    ) -> agent_client_protocol::Result<acp::SetSessionConfigOptionResponse> {
        let managed = self.active_session(&request.session_id).await?;
        let value = request
            .value
            .as_value_id()
            .ok_or_else(|| invalid_params("configuration option requires a value ID"))?
            .0
            .as_ref();
        match request.config_id.0.as_ref() {
            MODEL_CONFIG_ID => {
                let (provider, model) = decode_model_value(value)?;
                managed
                    .session
                    .current()
                    .set_model(ProviderId::new(provider), ModelId::new(model))
                    .map_err(internal_error)?;
            }
            THINKING_CONFIG_ID => {
                let level = parse_thinking_level(value)?;
                managed
                    .session
                    .current()
                    .set_thinking_level(level)
                    .map_err(internal_error)?;
            }
            id => {
                return Err(invalid_params(format!(
                    "unknown configuration option: {id}"
                )));
            }
        }
        Ok(acp::SetSessionConfigOptionResponse::new(
            session_config_options(&managed.session),
        ))
    }

    fn spawn_prompt(
        self: &Arc<Self>,
        request: acp::PromptRequest,
        responder: Responder<acp::PromptResponse>,
        connection: ConnectionTo<agent_client_protocol::Client>,
    ) -> agent_client_protocol::Result<()> {
        let state = Arc::clone(self);
        connection.spawn({
            let task_connection = connection.clone();
            async move {
                let response = state.run_prompt(request, &task_connection).await;
                responder.respond_with_result(response)
            }
        })?;
        Ok(())
    }

    async fn run_prompt(
        &self,
        request: acp::PromptRequest,
        connection: &ConnectionTo<agent_client_protocol::Client>,
    ) -> agent_client_protocol::Result<acp::PromptResponse> {
        let managed = self.active_session(&request.session_id).await?;
        let _prompt = managed.prompt_gate.lock().await;
        let mut permission_requests = managed.permission_requests.lock().await;
        let permissions_enabled = self.options.tool_permission_timeout.is_some();
        let mut permissions_open = permissions_enabled;
        let messages = vec![Message::User(UserMessage {
            content: request
                .prompt
                .into_iter()
                .map(acp_prompt_block_to_pi)
                .collect::<agent_client_protocol::Result<Vec<_>>>()?,
            timestamp_ms: now_ms(),
        })];
        let agent = managed.session.current();
        let tool_origins: HashMap<String, pi_plugin::ToolOrigin> = agent
            .catalog()
            .tool_infos()
            .into_iter()
            .map(|info| (info.spec.name, info.discovery.origin))
            .collect();
        let mut subscription = agent.subscribe();
        let initial_revision = subscription.snapshot.revision;
        let prompt = agent.run_messages(messages);
        tokio::pin!(prompt);
        loop {
            tokio::select! {
                result = &mut prompt => {
                    let outcome = result.map_err(internal_error)?;
                    while let Ok(event) = subscription.events.try_recv() {
                        if event.revision > initial_revision {
                            send_projected_event(connection, &request.session_id, &event.event, permissions_enabled, &tool_origins)?;
                        }
                    }
                    return Ok(acp::PromptResponse::new(match outcome.stop {
                        AgentLoopStop::Completed | AgentLoopStop::TerminatedByTools => acp::StopReason::EndTurn,
                        AgentLoopStop::Aborted => acp::StopReason::Cancelled,
                        AgentLoopStop::ProviderError => acp::StopReason::Refusal,
                        AgentLoopStop::MaxToolIterations => acp::StopReason::MaxTurnRequests,
                    }));
                }
                pending = permission_requests.recv(), if permissions_open => {
                    let Some(pending) = pending else {
                        permissions_open = false;
                        continue;
                    };
                    // ToolExecutionStart precedes the hook in the agent stream.
                    // Publish it before asking the client to authorize that call.
                    while let Ok(event) = subscription.events.try_recv() {
                        if event.revision > initial_revision {
                            send_projected_event(connection, &request.session_id, &event.event, permissions_enabled, &tool_origins)?;
                        }
                    }
                    pending.dispatch(connection, request.session_id.clone(), &tool_origins)?;
                }
                event = subscription.events.recv() => {
                    match event {
                        Ok(event) if event.revision > initial_revision => {
                            send_projected_event(connection, &request.session_id, &event.event, permissions_enabled, &tool_origins)?;
                        }
                        Ok(_) => {}
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            return Err(internal_error("ACP event consumer lagged behind the Pi session"));
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                            return Err(internal_error("Pi session event stream closed during prompt"));
                        }
                    }
                }
            }
        }
    }

    async fn cancel(&self, notification: acp::CancelNotification) {
        if let Some(session) = self
            .sessions
            .lock()
            .await
            .get(notification.session_id.0.as_ref())
            .cloned()
        {
            session.session.abort();
        }
    }

    async fn active_session(
        &self,
        session_id: &acp::SessionId,
    ) -> agent_client_protocol::Result<Arc<ManagedSession>> {
        self.sessions
            .lock()
            .await
            .get(session_id.0.as_ref())
            .cloned()
            .ok_or_else(|| invalid_params(format!("unknown active session: {session_id}")))
    }

    async fn find_stored_session(
        &self,
        session_id: &str,
    ) -> agent_client_protocol::Result<Option<StoredSession>> {
        Ok(self.scan_sessions().await?.remove(session_id))
    }

    async fn scan_sessions(&self) -> agent_client_protocol::Result<HashMap<String, StoredSession>> {
        let repository = Arc::clone(&self.options.session_repository);
        let summaries = tokio::task::spawn_blocking(move || repository.list())
            .await
            .map_err(internal_error)?
            .map_err(internal_error)?;
        let mut sessions = HashMap::with_capacity(summaries.len());
        for summary in summaries {
            let cwd = summary
                .wire_fields
                .get("cwd")
                .and_then(|raw| serde_json::from_str::<PathBuf>(raw.get()).ok());
            let storage_key = summary.storage_key.unwrap_or_else(|| summary.id.clone());
            sessions.insert(
                summary.id.clone(),
                StoredSession {
                    id: summary.id,
                    created_at: summary.created_at,
                    cwd,
                    storage_key,
                },
            );
        }
        Ok(sessions)
    }

    async fn shutdown(&self) -> Result<(), AcpError> {
        let sessions = self
            .sessions
            .lock()
            .await
            .drain()
            .map(|(_, session)| session)
            .collect::<Vec<_>>();
        let mut first_error = None;
        for managed in sessions {
            managed.session.abort();
            if let Err(error) = self.manager.close_session(&managed.session).await {
                first_error.get_or_insert_with(|| error.to_string());
            }
            if let Some(mcp) = &managed.mcp
                && let Err(error) = mcp.shutdown().await
            {
                first_error.get_or_insert_with(|| error.to_string());
            }
        }
        first_error.map_or(Ok(()), |error| Err(AcpError::Cleanup(error)))
    }
}

async fn generation_overlay(
    servers: Vec<acp::McpServer>,
    cwd: &Path,
    oauth_store: Option<&McpOAuthCredentialStore>,
) -> agent_client_protocol::Result<(SessionGenerationOverlay, Option<McpToolSet>)> {
    if servers.is_empty() {
        return Ok((SessionGenerationOverlay::new(), None));
    }
    let configs = mcp_configs(servers, cwd)?;
    let auth = oauth_store.map_or_else(McpClientAuth::default, |store| {
        McpClientAuth::default().with_oauth_store(store.clone())
    });
    let tools = McpToolSet::connect_with_auth(configs, auth).await.map_err(|error| {
        if let McpError::AuthorizationRequired(required) = error {
            acp::Error::auth_required().data(serde_json::json!({
                "server": required.server,
                "message": format!("{}; authorize externally, then retry ACP session creation. ACP does not open a browser or load local MCP definitions.", required.guidance())
            }))
        } else {
            internal_error(error)
        }
    })?;
    let overlay_tools = tools.clone();
    let overlay = SessionGenerationOverlay::new().with_plugin(move || overlay_tools.plugin());
    Ok((overlay, Some(tools)))
}

fn mcp_configs(
    servers: Vec<acp::McpServer>,
    cwd: &Path,
) -> agent_client_protocol::Result<Vec<McpServerConfig>> {
    let mut configs = Vec::with_capacity(servers.len());
    for server in servers {
        match server {
            acp::McpServer::Stdio(server) => {
                if !server.command.is_absolute() {
                    return Err(invalid_params(format!(
                        "MCP command for {} must be an absolute path",
                        server.name
                    )));
                }
                let env = server
                    .env
                    .into_iter()
                    .map(|variable| (variable.name, variable.value))
                    .collect::<BTreeMap<_, _>>();
                configs.push(
                    McpServerConfig::stdio(server.name, server.command.to_string_lossy())
                        .args(server.args)
                        .env(env)
                        .cwd(cwd),
                );
            }
            acp::McpServer::Http(server) => {
                let headers = server
                    .headers
                    .into_iter()
                    .map(|header| (header.name, header.value))
                    .collect();
                configs.push(McpServerConfig::http(server.name, server.url).headers(headers));
            }
            acp::McpServer::Sse(_) => {
                return Err(invalid_params(
                    "legacy HTTP+SSE is not supported; use a Streamable HTTP MCP endpoint",
                ));
            }
            _ => return Err(invalid_params("unsupported MCP transport")),
        }
    }
    Ok(configs)
}

fn reject_additional_directories(paths: &[PathBuf]) -> agent_client_protocol::Result<()> {
    if paths.is_empty() {
        Ok(())
    } else {
        Err(invalid_params(
            "additionalDirectories is not supported by this ACP endpoint",
        ))
    }
}

fn header_cwd(header: &SessionHeader) -> Option<PathBuf> {
    header.wire_field_as::<PathBuf>("cwd").ok().flatten()
}

fn canonical_session_cwd(path: &Path) -> agent_client_protocol::Result<PathBuf> {
    if !path.is_absolute() {
        return Err(invalid_params("session cwd must be an absolute path"));
    }
    let cwd = path.canonicalize().map_err(|error| {
        invalid_params(format!(
            "cannot access session cwd {}: {error}",
            path.display()
        ))
    })?;
    if !cwd.is_dir() {
        return Err(invalid_params(format!(
            "session cwd is not a directory: {}",
            cwd.display()
        )));
    }
    Ok(cwd)
}

fn replay_transcript(
    session: &PiSession,
    connection: &ConnectionTo<agent_client_protocol::Client>,
) -> agent_client_protocol::Result<()> {
    let id = session.id();
    let document = session.current().history().load().map_err(internal_error)?;
    for record in document.branch().map_err(internal_error)? {
        let SessionEntry::Message(entry) = &*record.entry else {
            continue;
        };
        let Some(message) = entry.message.as_standard() else {
            continue;
        };
        match message {
            Message::User(message) => {
                for content in &message.content {
                    if let Some(content) = pi_content_to_acp(content) {
                        connection.send_notification(acp::SessionNotification::new(
                            id.clone(),
                            acp::SessionUpdate::UserMessageChunk(acp::ContentChunk::new(content)),
                        ))?;
                    }
                }
            }
            Message::Assistant(message) => {
                for content in &message.content {
                    let update = match content {
                        PiContentBlock::Text(text) => Some(acp::SessionUpdate::AgentMessageChunk(
                            acp::ContentChunk::new(acp::ContentBlock::Text(acp::TextContent::new(
                                text.text.clone(),
                            ))),
                        )),
                        PiContentBlock::Thinking(thinking) => {
                            Some(acp::SessionUpdate::AgentThoughtChunk(
                                acp::ContentChunk::new(acp::ContentBlock::Text(
                                    acp::TextContent::new(thinking.thinking.clone()),
                                )),
                            ))
                        }
                        PiContentBlock::Image(_) | PiContentBlock::ToolCall(_) => None,
                    };
                    if let Some(update) = update {
                        connection
                            .send_notification(acp::SessionNotification::new(id.clone(), update))?;
                    }
                }
            }
            Message::System(_) | Message::ToolResult(_) | Message::Custom(_) => {}
        }
    }
    Ok(())
}

fn acp_prompt_block_to_pi(
    content: acp::ContentBlock,
) -> agent_client_protocol::Result<PiContentBlock> {
    match content {
        acp::ContentBlock::Text(text) => Ok(PiContentBlock::Text(PiTextContent::new(text.text))),
        acp::ContentBlock::Image(image) => Ok(PiContentBlock::Image(pi_core::ImageContent {
            data: image.data,
            mime_type: image.mime_type,
        })),
        acp::ContentBlock::ResourceLink(resource) => Ok(PiContentBlock::Text(PiTextContent::new(
            format!("[Resource: {}]({})", resource.name, resource.uri),
        ))),
        acp::ContentBlock::Resource(resource) => match resource.resource {
            acp::EmbeddedResourceResource::TextResourceContents(resource) => {
                Ok(PiContentBlock::Text(PiTextContent::new(format!(
                    "<resource uri=\"{}\">\n{}\n</resource>",
                    resource.uri, resource.text
                ))))
            }
            acp::EmbeddedResourceResource::BlobResourceContents(resource) => {
                Ok(PiContentBlock::Text(PiTextContent::new(format!(
                    "[Embedded binary resource: {} ({})]",
                    resource.uri,
                    resource
                        .mime_type
                        .as_deref()
                        .unwrap_or("application/octet-stream")
                ))))
            }
            _ => Err(invalid_params("unsupported embedded resource")),
        },
        acp::ContentBlock::Audio(_) => Err(invalid_params("audio prompts are not supported")),
        _ => Err(invalid_params("unsupported ACP prompt content")),
    }
}

fn pi_content_to_acp(content: &PiContentBlock) -> Option<acp::ContentBlock> {
    match content {
        PiContentBlock::Text(text) => Some(acp::ContentBlock::Text(acp::TextContent::new(
            text.text.clone(),
        ))),
        PiContentBlock::Image(image) => Some(acp::ContentBlock::Image(acp::ImageContent::new(
            image.data.clone(),
            image.mime_type.clone(),
        ))),
        PiContentBlock::Thinking(_) | PiContentBlock::ToolCall(_) => None,
    }
}

fn project_event(
    event: &AgentSessionEvent,
    tool_origins: &HashMap<String, pi_plugin::ToolOrigin>,
) -> Option<acp::SessionUpdate> {
    match event {
        AgentSessionEvent::Agent(event) => match event.as_ref() {
            AgentEvent::MessageUpdate { update, .. } => match update.as_ref() {
                StreamEvent::TextDelta { delta, .. } => Some(
                    acp::SessionUpdate::AgentMessageChunk(acp::ContentChunk::new(
                        acp::ContentBlock::Text(acp::TextContent::new(delta.clone())),
                    )),
                ),
                StreamEvent::ThinkingDelta { delta, .. } => Some(
                    acp::SessionUpdate::AgentThoughtChunk(acp::ContentChunk::new(
                        acp::ContentBlock::Text(acp::TextContent::new(delta.clone())),
                    )),
                ),
                _ => None,
            },
            AgentEvent::ToolExecutionStart {
                tool_call_id,
                tool_name,
                args,
            } => Some(acp::SessionUpdate::ToolCall(
                acp::ToolCall::new(tool_call_id.as_str().to_string(), tool_name.clone())
                    .kind(tool_kind(tool_name, tool_origins.get(tool_name).copied()))
                    .status(acp::ToolCallStatus::InProgress)
                    .raw_input(raw_json_value(args)),
            )),
            AgentEvent::ToolExecutionUpdate {
                tool_call_id,
                partial_result,
                ..
            } => Some(acp::SessionUpdate::ToolCallUpdate(
                acp::ToolCallUpdate::new(
                    tool_call_id.as_str().to_string(),
                    acp::ToolCallUpdateFields::new()
                        .status(acp::ToolCallStatus::InProgress)
                        .content(tool_result_content(&partial_result.content))
                        .raw_output(tool_result_raw(partial_result)),
                ),
            )),
            AgentEvent::ToolExecutionEnd {
                tool_call_id,
                result,
                is_error,
                ..
            } => Some(acp::SessionUpdate::ToolCallUpdate(
                acp::ToolCallUpdate::new(
                    tool_call_id.as_str().to_string(),
                    acp::ToolCallUpdateFields::new()
                        .status(if *is_error {
                            acp::ToolCallStatus::Failed
                        } else {
                            acp::ToolCallStatus::Completed
                        })
                        .content(tool_result_content(&result.content))
                        .raw_output(tool_result_raw(result)),
                ),
            )),
            _ => None,
        },
        AgentSessionEvent::SessionInfoChanged { name } => {
            Some(acp::SessionUpdate::SessionInfoUpdate(
                acp::SessionInfoUpdate::new().title(name.clone()),
            ))
        }
        _ => None,
    }
}

fn send_projected_event(
    connection: &ConnectionTo<agent_client_protocol::Client>,
    session_id: &acp::SessionId,
    event: &AgentSessionEvent,
    permissions_enabled: bool,
    tool_origins: &HashMap<String, pi_plugin::ToolOrigin>,
) -> agent_client_protocol::Result<()> {
    if let Some(mut update) = project_event(event, tool_origins) {
        if permissions_enabled && let acp::SessionUpdate::ToolCall(call) = &mut update {
            call.status = acp::ToolCallStatus::Pending;
        }
        connection.send_notification(acp::SessionNotification::new(session_id.clone(), update))?;
    }
    Ok(())
}

fn tool_result_content(content: &[PiContentBlock]) -> Vec<acp::ToolCallContent> {
    content
        .iter()
        .filter_map(pi_content_to_acp)
        .map(acp::ToolCallContent::from)
        .collect()
}

fn tool_result_raw(result: &pi_core::ToolResult) -> serde_json::Value {
    serde_json::json!({
        "content": result.content,
        "details": result.details,
        "isError": result.is_error,
        "terminate": result.terminate,
    })
}

fn raw_json_value(raw: &RawValue) -> Value {
    serde_json::from_str(raw.get()).expect("validated raw JSON deserializes as a value")
}

pub(crate) fn tool_kind(name: &str, origin: Option<pi_plugin::ToolOrigin>) -> acp::ToolKind {
    if origin == Some(pi_plugin::ToolOrigin::Mcp) {
        return acp::ToolKind::Fetch;
    }
    let name = name.to_ascii_lowercase();
    if name.contains("read") || name.ends_with("ls") {
        acp::ToolKind::Read
    } else if name.contains("write") || name.contains("edit") {
        acp::ToolKind::Edit
    } else if name.contains("grep") || name.contains("find") || name.contains("search") {
        acp::ToolKind::Search
    } else if name.contains("bash") || name.contains("shell") || name.contains("exec") {
        acp::ToolKind::Execute
    } else {
        acp::ToolKind::Other
    }
}

fn session_config_options(session: &PiSession) -> Vec<acp::SessionConfigOption> {
    let current = session.current();
    let state = current.snapshot().agent;
    let mut grouped = BTreeMap::<String, Vec<acp::SessionConfigSelectOption>>::new();
    let mut current_model_is_listed = false;
    for model in current.catalog().available_models() {
        current_model_is_listed |=
            model.provider == state.provider_id && model.id == state.model_id;
        grouped.entry(model.provider.to_string()).or_default().push(
            acp::SessionConfigSelectOption::new(
                encode_model_value(&model.provider, &model.id),
                model.name,
            ),
        );
    }
    if !current_model_is_listed {
        grouped
            .entry(state.provider_id.to_string())
            .or_default()
            .push(acp::SessionConfigSelectOption::new(
                encode_model_value(&state.provider_id, &state.model_id),
                state.model_id.to_string(),
            ));
    }
    let groups = grouped
        .into_iter()
        .map(|(provider, options)| {
            acp::SessionConfigSelectGroup::new(provider.clone(), provider, options)
        })
        .collect::<Vec<_>>();
    let model = acp::SessionConfigOption::select(
        MODEL_CONFIG_ID,
        "Model",
        encode_model_value(&state.provider_id, &state.model_id),
        groups,
    )
    .category(acp::SessionConfigOptionCategory::Model);
    let thinking_options = [
        ThinkingLevel::Off,
        ThinkingLevel::Minimal,
        ThinkingLevel::Low,
        ThinkingLevel::Medium,
        ThinkingLevel::High,
        ThinkingLevel::XHigh,
        ThinkingLevel::Max,
    ]
    .into_iter()
    .map(|level| acp::SessionConfigSelectOption::new(level.as_str(), thinking_level_name(level)))
    .collect::<Vec<_>>();
    let thinking = acp::SessionConfigOption::select(
        THINKING_CONFIG_ID,
        "Thinking",
        state.thinking_level.as_str(),
        thinking_options,
    )
    .category(acp::SessionConfigOptionCategory::ThoughtLevel);
    vec![model, thinking]
}

fn encode_model_value(provider: &ProviderId, model: &ModelId) -> String {
    serde_json::to_string(&(provider.as_str(), model.as_str()))
        .expect("model identifiers always serialize")
}

fn decode_model_value(value: &str) -> agent_client_protocol::Result<(String, String)> {
    serde_json::from_str::<(String, String)>(value)
        .map_err(|_| invalid_params("invalid model configuration value"))
}

fn parse_thinking_level(value: &str) -> agent_client_protocol::Result<ThinkingLevel> {
    match value {
        "off" => Ok(ThinkingLevel::Off),
        "minimal" => Ok(ThinkingLevel::Minimal),
        "low" => Ok(ThinkingLevel::Low),
        "medium" => Ok(ThinkingLevel::Medium),
        "high" => Ok(ThinkingLevel::High),
        "xhigh" => Ok(ThinkingLevel::XHigh),
        "max" => Ok(ThinkingLevel::Max),
        _ => Err(invalid_params(format!("invalid thinking level: {value}"))),
    }
}

const fn thinking_level_name(level: ThinkingLevel) -> &'static str {
    match level {
        ThinkingLevel::Off => "Off",
        ThinkingLevel::Minimal => "Minimal",
        ThinkingLevel::Low => "Low",
        ThinkingLevel::Medium => "Medium",
        ThinkingLevel::High => "High",
        ThinkingLevel::XHigh => "Extra high",
        ThinkingLevel::Max => "Maximum",
    }
}

async fn shutdown_mcp(mcp: &Option<McpToolSet>) {
    if let Some(mcp) = mcp {
        let _ = mcp.shutdown().await;
    }
}

fn invalid_params(message: impl ToString) -> agent_client_protocol::Error {
    agent_client_protocol::Error::invalid_params().data(message.to_string())
}

fn internal_error(error: impl ToString) -> agent_client_protocol::Error {
    agent_client_protocol::util::internal_error(error.to_string())
}

fn comparable_path(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

#[cfg(test)]
mod tests {
    #[test]
    fn tool_kind_prefers_mcp_origin_over_name_substrings() {
        for mcp_tool in [
            "mcp__github__read_issue",
            "mcp__db__write_row",
            "mcp__code__search",
            "mcp__runner__exec",
            "read_mcp_resource",
            "list_mcp_resources",
        ] {
            assert_eq!(
                tool_kind(mcp_tool, Some(pi_plugin::ToolOrigin::Mcp)),
                acp::ToolKind::Fetch,
                "MCP tool {mcp_tool} must report ToolKind::Fetch"
            );
        }
        assert_eq!(
            tool_kind("read", Some(pi_plugin::ToolOrigin::Local)),
            acp::ToolKind::Read
        );
        assert_eq!(
            tool_kind("mcp__local_imposter", Some(pi_plugin::ToolOrigin::Local)),
            acp::ToolKind::Other
        );
    }

    #[test]
    fn maps_http_headers_verbatim_and_rejects_legacy_sse() {
        let servers = vec![acp::McpServer::Http(
            acp::McpServerHttp::new("remote", "https://example.com/mcp").headers(vec![
                acp::HttpHeader::new("Authorization", "Bearer ${LITERAL}"),
            ]),
        )];
        let configs = mcp_configs(servers, Path::new("/tmp")).unwrap();
        assert_eq!(
            configs,
            vec![
                McpServerConfig::http("remote", "https://example.com/mcp").headers(BTreeMap::from(
                    [("Authorization".into(), "Bearer ${LITERAL}".into())]
                ))
            ]
        );
        let old = vec![acp::McpServer::Sse(acp::McpServerSse::new(
            "old",
            "https://example.com/sse",
        ))];
        assert!(mcp_configs(old, Path::new("/tmp")).is_err());
    }
    use std::sync::Mutex as StdMutex;

    use agent_client_protocol::{ByteStreams, Client};
    use pi_agent::AgentOptions;
    use pi_runtime::PiRuntime;
    use pi_session::{AgentSessionOptions, PreparedSessionGeneration, SessionGenerationRequest};
    use pi_test_support::{ScriptedProviderPlugin, ScriptedTurn};
    use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

    use super::*;

    fn test_manager(turn: ScriptedTurn) -> MultiSessionManager {
        MultiSessionManager::new(move |request: SessionGenerationRequest| {
            let turn = turn.clone();
            async move {
                let generation_overlay = request.generation_overlay;
                let mut builder = PiRuntime::builder()
                    .provider(ScriptedProviderPlugin::scripted([turn]))
                    .agent_options(AgentOptions {
                        provider_id: ProviderId::new("scripted"),
                        model_id: ModelId::new("test"),
                        ..AgentOptions::default()
                    });
                builder = generation_overlay.apply_to(builder);
                let runtime = builder.build()?;
                Ok(PreparedSessionGeneration::new(
                    runtime,
                    AgentSessionOptions::default(),
                ))
            }
        })
    }

    #[tokio::test]
    async fn stable_v1_round_trip_covers_prompt_config_and_session_lifecycle() {
        let directory = tempfile::tempdir().unwrap();
        let manager = test_manager(ScriptedTurn::Text("hello from pi".to_string()));
        let server = AcpServer::new(manager.clone(), AcpOptions::in_memory());
        let updates = Arc::new(StdMutex::new(Vec::<acp::SessionUpdate>::new()));
        let received = Arc::clone(&updates);

        let (client_writer, server_reader) = tokio::io::duplex(64 * 1024);
        let (server_writer, client_reader) = tokio::io::duplex(64 * 1024);
        let server_transport =
            ByteStreams::new(server_writer.compat_write(), server_reader.compat());
        let client_transport =
            ByteStreams::new(client_writer.compat_write(), client_reader.compat());
        let server_task = tokio::spawn(server.serve(server_transport));

        Client
            .builder()
            .on_receive_notification(
                async move |notification: acp::SessionNotification, _connection| {
                    received
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .push(notification.update);
                    Ok(())
                },
                on_receive_notification!(),
            )
            .connect_with(client_transport, async |connection| {
                let initialized = connection
                    .send_request(acp::InitializeRequest::new(ProtocolVersion::V1))
                    .block_task()
                    .await?;
                assert_eq!(initialized.protocol_version, ProtocolVersion::V1);
                assert!(initialized.agent_capabilities.load_session);
                assert!(initialized.agent_capabilities.mcp_capabilities.http);
                assert!(!initialized.agent_capabilities.mcp_capabilities.sse);
                assert!(
                    initialized
                        .agent_capabilities
                        .session_capabilities
                        .list
                        .is_some()
                );

                let cwd = directory.path().canonicalize().unwrap();
                let created = connection
                    .send_request(acp::NewSessionRequest::new(cwd.clone()))
                    .block_task()
                    .await?;
                assert!(created.config_options.is_some());
                let session_id = created.session_id.clone();

                let configured = connection
                    .send_request(acp::SetSessionConfigOptionRequest::new(
                        session_id.clone(),
                        THINKING_CONFIG_ID,
                        "minimal",
                    ))
                    .block_task()
                    .await?;
                assert!(configured.config_options.iter().any(|option| {
                    option.id.0.as_ref() == THINKING_CONFIG_ID
                        && matches!(
                            &option.kind,
                            acp::SessionConfigKind::Select(select)
                                if select.current_value.0.as_ref() == "minimal"
                        )
                }));

                let prompted = connection
                    .send_request(acp::PromptRequest::new(
                        session_id.clone(),
                        vec![acp::ContentBlock::Text(acp::TextContent::new("hello"))],
                    ))
                    .block_task()
                    .await?;
                assert_eq!(prompted.stop_reason, acp::StopReason::EndTurn);

                connection
                    .send_request(acp::CloseSessionRequest::new(session_id.clone()))
                    .block_task()
                    .await?;

                let listed = connection
                    .send_request(acp::ListSessionsRequest::new().cwd(cwd.clone()))
                    .block_task()
                    .await?;
                assert!(
                    listed
                        .sessions
                        .iter()
                        .any(|session| session.session_id == session_id)
                );

                connection
                    .send_request(acp::ResumeSessionRequest::new(
                        session_id.clone(),
                        cwd.clone(),
                    ))
                    .block_task()
                    .await?;
                connection
                    .send_request(acp::CloseSessionRequest::new(session_id.clone()))
                    .block_task()
                    .await?;

                connection
                    .send_request(acp::LoadSessionRequest::new(session_id.clone(), cwd))
                    .block_task()
                    .await?;
                connection
                    .send_request(acp::CloseSessionRequest::new(session_id))
                    .block_task()
                    .await?;
                Ok(())
            })
            .await
            .unwrap();

        server_task.await.unwrap().unwrap();
        let updates = updates
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(updates.iter().any(|update| matches!(
            update,
            acp::SessionUpdate::AgentMessageChunk(chunk)
                if matches!(&chunk.content, acp::ContentBlock::Text(text) if text.text == "hello from pi")
        )));
        assert!(manager.sessions().is_empty());
    }

    #[tokio::test]
    async fn cancel_notification_interrupts_an_in_flight_prompt() {
        let directory = tempfile::tempdir().unwrap();
        let manager = test_manager(ScriptedTurn::WaitForAbort);
        let observed_manager = manager.clone();
        let server = AcpServer::new(manager.clone(), AcpOptions::in_memory());

        let (client_writer, server_reader) = tokio::io::duplex(64 * 1024);
        let (server_writer, client_reader) = tokio::io::duplex(64 * 1024);
        let server_transport =
            ByteStreams::new(server_writer.compat_write(), server_reader.compat());
        let client_transport =
            ByteStreams::new(client_writer.compat_write(), client_reader.compat());
        let server_task = tokio::spawn(server.serve(server_transport));

        Client
            .connect_with(client_transport, async |connection| {
                connection
                    .send_request(acp::InitializeRequest::new(ProtocolVersion::V1))
                    .block_task()
                    .await?;
                let created = connection
                    .send_request(acp::NewSessionRequest::new(
                        directory.path().canonicalize().unwrap(),
                    ))
                    .block_task()
                    .await?;
                let prompt = connection
                    .send_request(acp::PromptRequest::new(
                        created.session_id.clone(),
                        vec![acp::ContentBlock::Text(acp::TextContent::new("wait"))],
                    ))
                    .block_task();
                let mut started = false;
                for _ in 0..1_000 {
                    started = observed_manager
                        .sessions()
                        .iter()
                        .any(|session| session.current().snapshot().agent.is_running);
                    if started {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
                assert!(started, "the ACP prompt did not reach the Pi agent loop");
                connection
                    .send_notification(acp::CancelNotification::new(created.session_id.clone()))?;
                let response = prompt.await?;
                assert_eq!(response.stop_reason, acp::StopReason::Cancelled);
                connection
                    .send_request(acp::CloseSessionRequest::new(created.session_id))
                    .block_task()
                    .await?;
                Ok(())
            })
            .await
            .unwrap();

        server_task.await.unwrap().unwrap();
        assert!(manager.sessions().is_empty());
    }
}
