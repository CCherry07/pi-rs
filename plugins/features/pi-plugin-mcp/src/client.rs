//! Protocol-neutral MCP client integration for Pi runtime generations.
//!
//! This module owns MCP transports, discovery, invocation, and cleanup. It has
//! no knowledge of ACP or Pi session persistence; callers adapt their wire
//! configuration into [`McpServerConfig`] and inject [`McpToolSet::plugin`]
//! through their own generation seam.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use pi_core::{
    ContentBlock, PluginId, TextContent, ToolCallId, ToolExecutionMode, ToolResult, ToolSpec,
    ToolUpdate,
};
use pi_plugin::{
    AgentPluginContext, BeforeAgentStartEvent, BeforeAgentStartPatch, Plugin, PluginError,
    RegisterContext, Tool, ToolContext, ToolDiscovery, ToolError, ToolExposure, ToolNamespace,
    ToolUpdateSink,
};
use serde::{Deserialize, Serialize};
#[cfg(test)]
use serde_json::Value;
use serde_json::value::RawValue;
use tokio::sync::Mutex;

use crate::auth::{McpClientAuth, oauth_http_client};
use crate::client_handler::McpClientHandler;
use crate::directory::render_servers_section;
use crate::discovery::{DiscoveryRequest, DiscoveryResult, legacy_initialize_request};
use crate::naming::{identifier_component, qualified_tool_name};
use crate::peer::{McpHttpFailure, McpPeer, McpPeerError};
use crate::policy::{McpExposure, McpServerPolicy};
use crate::resources::create_resource_tools;
use crate::result::{normalize_input_schema_raw, project_raw_result_with_resources};
use crate::service::McpService;
use crate::transport::{HttpTransport, StdioTransport};
use crate::wire::RawRequest;
use crate::wire::RemoteTool as McpToolSpec;

mod discovery;
mod lifetime;
pub(crate) use lifetime::ConnectionUse;
pub(crate) mod operation;
use operation::ConnectionMode;
mod request;
pub(crate) use request::RequestOperation;
mod retry;
use retry::ConnectionFailure;

const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(3);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpServerConfig {
    pub name: String,
    pub transport: McpTransport,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oauth: Option<McpOAuthConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth: Option<McpProviderAuth>,
}

/// OAuth client settings for a Streamable HTTP server.
///
/// Secret values are resolved by the configuration owner immediately before a
/// connection or sign-in attempt. Debug output deliberately omits their values.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpOAuthConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_secret: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub callback_port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub callback_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_registration: Option<McpOAuthClientRegistration>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_server_metadata_url: Option<String>,
}

impl std::fmt::Debug for McpOAuthConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("McpOAuthConfig")
            .field("client_id", &self.client_id)
            .field(
                "client_secret",
                &self.client_secret.as_ref().map(|_| "[REDACTED]"),
            )
            .field("callback_port", &self.callback_port)
            .field("callback_url", &self.callback_url)
            .field("scope", &self.scope)
            .field("client_name", &self.client_name)
            .field("client_registration", &self.client_registration)
            .field("auth_server_metadata_url", &self.auth_server_metadata_url)
            .finish()
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum McpOAuthClientRegistration {
    #[default]
    Auto,
    Dcr,
    Cimd,
}

/// Use the current token of a registered Pi provider for every HTTP request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpProviderAuth {
    pub provider: String,
}

impl McpServerConfig {
    pub fn http(name: impl Into<String>, url: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            transport: McpTransport::Http {
                url: url.into(),
                headers: BTreeMap::new(),
            },
            oauth: None,
            auth: None,
        }
    }

    pub fn headers(mut self, headers: BTreeMap<String, String>) -> Self {
        if let McpTransport::Http {
            headers: configured,
            ..
        } = &mut self.transport
        {
            *configured = headers;
        }
        self
    }

    pub fn oauth(mut self, oauth: McpOAuthConfig) -> Self {
        self.oauth = Some(oauth);
        self
    }

    pub fn provider_auth(mut self, provider: impl Into<String>) -> Self {
        self.auth = Some(McpProviderAuth {
            provider: provider.into(),
        });
        self
    }

    pub fn stdio(name: impl Into<String>, command: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            transport: McpTransport::Stdio {
                command: command.into(),
                args: Vec::new(),
                env: BTreeMap::new(),
                cwd: None,
            },
            oauth: None,
            auth: None,
        }
    }

    pub fn args(mut self, args: impl IntoIterator<Item = impl Into<String>>) -> Self {
        if let McpTransport::Stdio {
            args: configured, ..
        } = &mut self.transport
        {
            *configured = args.into_iter().map(Into::into).collect();
        }
        self
    }

    pub fn env(mut self, env: BTreeMap<String, String>) -> Self {
        if let McpTransport::Stdio {
            env: configured, ..
        } = &mut self.transport
        {
            *configured = env;
        }
        self
    }

    pub fn cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        if let McpTransport::Stdio {
            cwd: configured, ..
        } = &mut self.transport
        {
            *configured = Some(cwd.into());
        }
        self
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum McpTransport {
    Http {
        url: String,
        #[serde(default)]
        headers: BTreeMap<String, String>,
    },
    Stdio {
        command: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        env: BTreeMap<String, String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<PathBuf>,
    },
}

// Transport configuration can contain credentials, including arguments and URLs.
impl std::fmt::Debug for McpTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Stdio { .. } => "Stdio { .. }",
            Self::Http { .. } => "Http { .. }",
        })
    }
}

#[derive(Debug, Clone)]
pub struct McpToolDescriptor {
    pub server_name: String,
    pub remote_name: String,
    pub name: String,
    pub label: String,
    pub description: String,
    pub parameters: Arc<RawValue>,
}

impl PartialEq for McpToolDescriptor {
    fn eq(&self, other: &Self) -> bool {
        self.server_name == other.server_name
            && self.remote_name == other.remote_name
            && self.name == other.name
            && self.label == other.label
            && self.description == other.description
            && self.parameters.get() == other.parameters.get()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum McpError {
    #[error("MCP server name must not be empty")]
    EmptyServerName,
    #[error("duplicate MCP server name: {0}")]
    DuplicateServerName(String),
    #[error("invalid MCP server name: {0} (use letters, digits, '_' and '-')")]
    InvalidServerName(String),
    #[error("MCP servers share the same namespace: {0}")]
    DuplicateNamespace(String),
    #[error("MCP stdio command for server {0} must not be empty")]
    EmptyCommand(String),
    #[error("invalid MCP HTTP configuration for server {server}: {message}")]
    InvalidHttp {
        server: String,
        message: &'static str,
    },
    #[error("MCP connection or tool discovery timed out for server {0}")]
    Timeout(String),
    #[error("failed to start MCP server {server}: {message}")]
    Start { server: String, message: String },
    #[error(transparent)]
    AuthorizationRequired(McpAuthorizationRequired),
    #[error("failed to initialize MCP server {server}: {message}")]
    Initialize { server: String, message: String },
    #[error("failed to list tools from MCP server {server}: {message}")]
    ListTools { server: String, message: String },
    #[error("duplicate qualified MCP tool name: {0}")]
    DuplicateTool(String),
    #[error("failed to shut down MCP server {server}: {message}")]
    Shutdown { server: String, message: String },
}

/// Actionable authentication state. The server's challenge is deliberately
/// excluded from Debug/Display because it may contain endpoint or account data.
#[derive(Clone)]
pub struct McpAuthorizationRequired {
    pub server: String,
    pub provider: Option<String>,
    pub static_authorization: bool,
    pub(crate) challenge: Option<String>,
}

impl McpAuthorizationRequired {
    pub fn guidance(&self) -> String {
        if self.static_authorization {
            "update the configured Authorization header".into()
        } else if let Some(provider) = &self.provider {
            format!("use pi auth login {provider}")
        } else {
            format!("use pi mcp login {}", self.server)
        }
    }
}

impl std::fmt::Display for McpAuthorizationRequired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "MCP server {} requires authorization; {}",
            self.server,
            self.guidance()
        )
    }
}
impl std::fmt::Debug for McpAuthorizationRequired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, f)
    }
}
impl std::error::Error for McpAuthorizationRequired {}

/// Connected MCP servers and the Pi tools discovered from them.
///
/// Clones share transport ownership; [`Self::plugin`] creates the lightweight
/// generation-local adapter that registers the discovered tools.
#[derive(Clone)]
pub struct McpToolSet {
    inner: Arc<McpPool>,
}

impl std::fmt::Debug for McpToolSet {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("McpToolSet")
            .field("servers", &self.inner.servers.len())
            .field("tools", &self.inner.tools.len())
            .finish()
    }
}

#[derive(Clone)]
pub(crate) struct McpOfferedTool {
    pub(crate) name: String,
    pub(crate) description: String,
    pub(crate) exposure: McpExposure,
}

struct McpPool {
    inventory: BTreeMap<String, Vec<McpOfferedTool>>,
    authorization_required: Vec<McpAuthorizationRequired>,
    servers: Vec<Arc<ConnectedServer>>,
    tools: Vec<Arc<McpTool>>,
    resource_tools: Vec<Arc<dyn Tool>>,
}

/// Transport setup data only; never retain a generation's executable policy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct McpConnectionOptions {
    root: Option<PathBuf>,
    log_path: Option<PathBuf>,
    mode: ConnectionMode,
}

impl McpConnectionOptions {
    pub(crate) fn supervised(mut self) -> Self {
        self.mode = ConnectionMode::Supervised;
        self
    }
}

impl From<&McpServerPolicy> for McpConnectionOptions {
    fn from(policy: &McpServerPolicy) -> Self {
        Self {
            root: policy.root.clone(),
            log_path: policy.log_path.clone(),
            mode: ConnectionMode::Explicit,
        }
    }
}

/// Shareable data-plane lifetime, independent of generation tools and policy.
/// The metadata is captured once after the handshake, not a live registry.
pub(crate) struct McpConnection {
    name: String,
    provider_auth: Option<String>,
    metadata: DiscoveryResult,
    discovery_revision: u64,
    discovery: discovery::DiscoveryControl,
    dispatch: Arc<operation::DispatchGate>,
    active_requests: std::sync::atomic::AtomicUsize,
    draining: std::sync::atomic::AtomicBool,
    handler: McpClientHandler,
    peer: Arc<McpPeer>,
    service: Mutex<Option<McpService>>,
}

impl McpConnection {
    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    pub(crate) fn metadata(&self) -> &DiscoveryResult {
        &self.metadata
    }

    /// Initial discovery covers notifications before this baseline, never ones during it.
    pub(crate) fn tool_changes(&self) -> Option<(u64, tokio::sync::watch::Receiver<u64>)> {
        self.metadata.capabilities().tools().then(|| {
            (
                self.discovery_revision,
                self.handler.tools_changed.subscribe(),
            )
        })
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.peer.is_closed()
    }

    /// Invalidate the transport synchronously even if an old generation keeps a
    /// view alive. Cleanup can still be awaited separately through `close`.
    pub(crate) fn cancel(&self) {
        self.dispatch.retire();
        self.discovery.cancel();
        self.peer.fail_nowait(McpPeerError::Cancelled(Some(
            "MCP connection retired".to_owned(),
        )));
    }

    fn instructions(&self) -> Option<&str> {
        self.metadata
            .instructions()
            .map(str::trim)
            .filter(|value| !value.is_empty())
    }

    pub(crate) async fn close(&self) -> Result<(), McpError> {
        self.dispatch.retire();
        self.discovery.cancel();
        let Some(service) = self.service.lock().await.take() else {
            return Ok(());
        };
        let result = service.close(SHUTDOWN_TIMEOUT).await;
        self.handler.stderr.finish().await;
        match result {
            Ok(()) => Ok(()),
            Err(error) => Err(McpError::Shutdown {
                server: self.name.clone(),
                message: error.to_string(),
            }),
        }
    }
}

/// Immutable generation view: request deadlines and exposure remain local even
/// when another view retains the same connection.
pub(crate) struct ConnectedServer {
    pub(crate) name: String,
    policy: McpServerPolicy,
    connection: Arc<McpConnection>,
    binding: Option<request::ConnectionBinding>,
}

impl ConnectedServer {
    fn new(connection: Arc<McpConnection>, policy: McpServerPolicy) -> Arc<Self> {
        Arc::new(Self {
            name: connection.name().to_string(),
            policy,
            connection,
            binding: None,
        })
    }
}

#[derive(Default)]
struct McpToolSetBuilder {
    inventory: BTreeMap<String, Vec<McpOfferedTool>>,
    servers: Vec<Arc<ConnectedServer>>,
    tools: Vec<Arc<McpTool>>,
    names: HashSet<String>,
}

impl McpToolSetBuilder {
    fn add_connection(
        &mut self,
        connection: Arc<McpConnection>,
        remote_tools: Vec<McpToolSpec>,
        policy: McpServerPolicy,
    ) -> Result<(), McpError> {
        let server = ConnectedServer::new(connection, policy);
        self.inventory.insert(
            server.name.clone(),
            remote_tools
                .iter()
                .map(|tool| McpOfferedTool {
                    name: tool.name.to_string(),
                    description: tool.description.as_deref().unwrap_or_default().to_owned(),
                    exposure: server.policy.exposure_for(&tool.name),
                })
                .collect(),
        );
        // Assign before filtering so hidden collision peers cannot change visible names.
        let mut plain_counts = HashMap::new();
        let mut remote_names = HashSet::new();
        for remote in &remote_tools {
            if !remote_names.insert(remote.name.to_string()) {
                return Err(McpError::DuplicateTool(format!(
                    "{}/{}",
                    server.name, remote.name
                )));
            }
            *plain_counts
                .entry(qualified_tool_name(&server.name, &remote.name, |_| false))
                .or_insert(0) += 1;
        }
        for remote in remote_tools {
            let name = qualified_tool_name(&server.name, &remote.name, |candidate| {
                self.names.contains(candidate)
                    || plain_counts.get(candidate).is_some_and(|count| *count > 1)
            });
            let hidden = server.policy.exposure_for(&remote.name) == McpExposure::Hidden;
            let tool = Arc::new(McpTool::new(Arc::clone(&server), remote, name));
            if !self.names.insert(tool.descriptor.name.clone()) {
                return Err(McpError::DuplicateTool(tool.descriptor.name.clone()));
            }
            if !hidden {
                self.tools.push(tool);
            }
        }
        self.servers.push(server);
        Ok(())
    }

    fn finish(self, authorization_required: Vec<McpAuthorizationRequired>) -> McpToolSet {
        let resource_tools = create_resource_tools(
            self.servers
                .iter()
                .filter(|server| server.resources_visible())
                .cloned()
                .collect(),
        );
        McpToolSet {
            inner: Arc::new(McpPool {
                inventory: self.inventory,
                authorization_required,
                servers: self.servers,
                tools: self.tools,
                resource_tools,
            }),
        }
    }
}

impl McpToolSet {
    /// Starts every configured server and discovers its complete tool catalog.
    /// If any server fails, already-started services are dropped and cancelled.
    pub async fn connect(configs: Vec<McpServerConfig>) -> Result<Self, McpError> {
        Self::connect_with_auth(configs, McpClientAuth::default()).await
    }

    /// Connects using host-supplied provider and OAuth credential dependencies.
    pub async fn connect_with_auth(
        configs: Vec<McpServerConfig>,
        auth: McpClientAuth,
    ) -> Result<Self, McpError> {
        Self::connect_with_policies_and_auth(
            configs
                .into_iter()
                .map(|config| (config, McpServerPolicy::direct()))
                .collect(),
            auth,
        )
        .await
    }

    #[cfg(test)]
    pub(crate) async fn connect_with_policies(
        configs: Vec<(McpServerConfig, McpServerPolicy)>,
    ) -> Result<Self, McpError> {
        Self::connect_with_policies_and_auth(configs, McpClientAuth::default()).await
    }

    pub(crate) async fn connect_with_policies_and_auth(
        configs: Vec<(McpServerConfig, McpServerPolicy)>,
        auth: McpClientAuth,
    ) -> Result<Self, McpError> {
        Self::connect_generation(configs, auth, false).await
    }

    pub(crate) fn authorization_required(&self) -> &[McpAuthorizationRequired] {
        &self.inner.authorization_required
    }

    /// Product preparation may keep the control plane reachable for auth-only
    /// failures. Invalid configuration and all other connection failures remain fatal.
    pub(crate) async fn connect_generation(
        configs: Vec<(McpServerConfig, McpServerPolicy)>,
        auth: McpClientAuth,
        allow_pending_authorization: bool,
    ) -> Result<Self, McpError> {
        validate_configs(
            &configs
                .iter()
                .map(|(config, _)| config.clone())
                .collect::<Vec<_>>(),
        )?;
        let mut builder = McpToolSetBuilder::default();
        let mut authorization_required = Vec::new();
        let mut owners = BTreeMap::new();

        for (config, policy) in configs {
            // Explicit pools use the same bounded exact-slot replacement mechanism,
            // but own their slots directly instead of borrowing a generation lease.
            let options = McpConnectionOptions::from(&policy).supervised();
            let input = crate::supervisor::ConnectionInput::new(
                config.clone(),
                options.clone(),
                auth.clone(),
                [0; 32],
            )?;
            let discovered = connect_inventory(config, options, auth.clone()).await;
            let (connection, remote_tools) = match discovered {
                Ok(discovered) => discovered,
                Err(McpError::AuthorizationRequired(required)) if allow_pending_authorization => {
                    authorization_required.push(required);
                    continue;
                }
                Err(error) => return Err(error),
            };
            owners.insert(
                connection.name().to_owned(),
                crate::supervisor::OwnedConnectionSlot::ready(
                    input,
                    connection.clone(),
                    remote_tools.clone(),
                ),
            );
            builder.add_connection(connection, remote_tools, policy)?;
        }
        builder
            .finish(authorization_required)
            .with_explicit_connections(owners)
    }

    /// Projects raw connections into a new immutable generation without reconnecting.
    /// Failure drops only this candidate's views, never closes shared transports.
    pub(crate) fn from_connections(
        connections: Vec<(Arc<McpConnection>, Vec<McpToolSpec>, McpServerPolicy)>,
        authorization_required: Vec<McpAuthorizationRequired>,
    ) -> Result<Self, McpError> {
        // Raw inventories have no validated config envelope. Reuse the identity rules
        // for both ready and auth-pending servers without inspecting transport values.
        let identities = connections
            .iter()
            .map(|(connection, _, _)| connection.name())
            .chain(
                authorization_required
                    .iter()
                    .map(|required| required.server.as_str()),
            )
            .map(|name| McpServerConfig::stdio(name, "inventory-only"))
            .collect::<Vec<_>>();
        validate_configs(&identities)?;
        let mut builder = McpToolSetBuilder::default();
        for (connection, remote_tools, policy) in connections {
            builder.add_connection(connection, remote_tools, policy)?;
        }
        Ok(builder.finish(authorization_required))
    }

    /// Returns a fresh plugin wrapper backed by the connected client pool.
    pub fn plugin(&self) -> Arc<dyn Plugin> {
        self.plugin_with_tool_search_registration(true)
    }

    pub(crate) fn plugin_with_tool_search_registration(
        &self,
        register_tool_search: bool,
    ) -> Arc<dyn Plugin> {
        Arc::new(McpToolPlugin {
            pool: self.clone(),
            register_tool_search,
        })
    }

    /// Descriptors of exposed server tools. Shared resource tools are registered by the plugin.
    pub fn tools(&self) -> Vec<McpToolDescriptor> {
        self.inner
            .tools
            .iter()
            .map(|tool| tool.descriptor.clone())
            .collect()
    }

    /// Quarantine exact, already-qualified ordinary tool IDs in this generation view.
    /// Naming has already considered the complete inventory; neither survivors nor the raw
    /// transport inventory are rebuilt. Management inventory marks quarantined entries hidden.
    pub(crate) fn without_tools(&self, names: &[String]) -> Self {
        if names.is_empty() {
            return self.clone();
        }
        let names = names.iter().map(String::as_str).collect::<HashSet<_>>();
        let mut inventory = self.inner.inventory.clone();
        let mut tools = Vec::with_capacity(self.inner.tools.len());
        for tool in &self.inner.tools {
            if names.contains(tool.descriptor.name.as_str()) {
                if let Some(offered) = inventory.get_mut(&tool.server.name).and_then(|offered| {
                    offered
                        .iter_mut()
                        .find(|offered| offered.name == tool.remote_name)
                }) {
                    offered.exposure = McpExposure::Hidden;
                }
            } else {
                tools.push(tool.clone());
            }
        }
        Self {
            inner: Arc::new(McpPool {
                inventory,
                authorization_required: self.inner.authorization_required.clone(),
                servers: self.inner.servers.clone(),
                tools,
                resource_tools: self.inner.resource_tools.clone(),
            }),
        }
    }

    pub(crate) fn tool_names(&self) -> Vec<String> {
        self.inner
            .tools
            .iter()
            .map(|tool| tool.descriptor.name.clone())
            .chain(
                self.inner
                    .resource_tools
                    .iter()
                    .map(|tool| tool.spec().name),
            )
            .chain(self.needs_tool_search().then(|| "tool_search".to_string()))
            .collect()
    }

    fn needs_tool_search(&self) -> bool {
        self.inner
            .servers
            .iter()
            .any(|server| server.policy.uses_deferred())
    }

    fn resource_discovery(&self) -> ToolDiscovery {
        let direct = self.inner.servers.iter().any(|server| {
            server.resources_visible() && server.policy.exposure == McpExposure::Direct
        });
        ToolDiscovery {
            origin: pi_plugin::ToolOrigin::Mcp,
            exposure: if direct {
                ToolExposure::Direct
            } else {
                ToolExposure::Deferred
            },
            namespace: Some(ToolNamespace {
                name: "mcp_resources".into(),
                aliases: Vec::new(),
                description: Some("Resources provided by MCP servers".into()),
                instructions: Some(
                    self.inner
                        .servers
                        .iter()
                        .filter(|server| server.resources_visible())
                        .filter_map(|server| {
                            server.connection.instructions().map(|instructions| {
                                format!(
                                    "Instructions for MCP resources from `{}`:\n{instructions}",
                                    server.name
                                )
                            })
                        })
                        .collect::<Vec<_>>()
                        .join("\n\n"),
                ),
            }),
        }
    }

    pub(crate) fn connection_error(&self, name: &str) -> Option<String> {
        self.inner
            .servers
            .iter()
            .find(|server| server.name == name)
            .and_then(|server| {
                if let Some(binding) = &server.binding {
                    binding.diagnostic()
                } else {
                    server.connection.is_closed().then(|| {
                        server
                            .connection
                            .handler
                            .stderr
                            .message("Connection closed")
                    })
                }
            })
    }

    pub(crate) fn has_resources(&self, name: &str) -> bool {
        self.inner
            .servers
            .iter()
            .any(|server| server.name == name && server.resources_visible())
    }

    /// Read-only inventory, including tools deliberately omitted from the registry.
    pub(crate) fn offered_tools(&self, server: &str) -> &[McpOfferedTool] {
        self.inner
            .inventory
            .get(server)
            .map(Vec::as_slice)
            .unwrap_or_default()
    }

    pub(crate) fn tool_exposure_counts(&self, server: &str) -> (usize, usize, usize) {
        let mut direct = 0;
        let mut deferred = 0;
        let mut codemode = 0;
        for tool in self
            .inner
            .tools
            .iter()
            .filter(|tool| tool.server.name == server)
        {
            match tool.server.policy.exposure_for(&tool.remote_name) {
                McpExposure::Direct => direct += 1,
                McpExposure::Deferred => deferred += 1,
                McpExposure::Codemode => codemode += 1,
                McpExposure::Hidden => {}
            }
        }
        (direct, deferred, codemode)
    }

    pub(crate) fn prompt_patch(&self, event: BeforeAgentStartEvent) -> BeforeAgentStartPatch {
        // Only enabled servers enter the pool. Like Pi, directory reach follows their
        // configured exposure, independently of the current active entry points.
        let section = render_servers_section(
            self.inner
                .servers
                .iter()
                .filter(|server| server.policy.uses_codemode() || server.policy.uses_deferred())
                .map(|server| {
                    (
                        server.name.as_str(),
                        server.policy.description.as_deref(),
                        server.connection.instructions(),
                        if server.policy.uses_codemode() {
                            "codemode"
                        } else {
                            "tool_search"
                        },
                    )
                }),
        );
        crate::directory::prompt_patch(event, section.as_deref())
    }

    /// Closes all transports and waits for child-process cleanup.
    pub async fn shutdown(&self) -> Result<(), McpError> {
        let mut first_error = None;
        for server in &self.inner.servers {
            let result = match server
                .binding
                .as_ref()
                .and_then(request::ConnectionBinding::owned)
            {
                Some(owner) => owner.close().await,
                None => server.connection.close().await,
            };
            if let Err(error) = result {
                first_error.get_or_insert(error);
            }
        }
        first_error.map_or(Ok(()), Err)
    }
}

/// Discover raw inventory without retaining any generation-owned policy or tools.
/// One bound covers every handshake, discovery attempt and classified backoff.
pub(crate) async fn connect_inventory(
    config: McpServerConfig,
    options: McpConnectionOptions,
    auth: McpClientAuth,
) -> Result<(Arc<McpConnection>, Vec<McpToolSpec>), McpError> {
    let name = config.name.clone();
    tokio::time::timeout(
        CONNECT_TIMEOUT,
        retry::connect_discovered(config, options, auth),
    )
    .await
    .map_err(|_| McpError::Timeout(name))?
}

async fn connect_server(
    config: McpServerConfig,
    options: McpConnectionOptions,
    client_auth: McpClientAuth,
) -> Result<Arc<McpConnection>, ConnectionFailure> {
    let McpServerConfig {
        name,
        transport,
        oauth,
        auth,
    } = config;
    let mut handler = McpClientHandler::new(options.root.as_deref());
    let redactor = crate::diagnostics::Redactor::new(&transport, oauth.as_ref());
    handler.stderr = crate::diagnostics::StderrCapture::new(redactor.clone());
    handler.log = options
        .log_path
        .clone()
        .map(|path| crate::diagnostics::ServerLog::new(path, name.clone(), redactor));
    let service = connect_once(
        &name,
        &transport,
        oauth.as_ref(),
        auth.as_ref(),
        &client_auth,
        handler.clone(),
        options.mode,
    )
    .await?;
    let (service, metadata) = match service
        .discover(DiscoveryRequest::new(), CONNECT_TIMEOUT)
        .await
    {
        Ok(metadata) => (service, metadata),
        Err(error) if legacy_discovery_rejection(&error) => {
            let _ = service.close(SHUTDOWN_TIMEOUT).await;
            let fallback = connect_once(
                &name,
                &transport,
                oauth.as_ref(),
                auth.as_ref(),
                &client_auth,
                handler.clone(),
                options.mode,
            )
            .await?;
            let metadata = fallback
                .initialize(legacy_initialize_request(), CONNECT_TIMEOUT)
                .await
                .and_then(|result| {
                    DiscoveryResult::from_initialize(result)
                        .map_err(|error| McpPeerError::Protocol(error.to_string()))
                });
            match metadata {
                Ok(metadata) => (fallback, metadata),
                Err(error) => {
                    let diagnostic = handshake_diagnostic(
                        &name,
                        &transport,
                        auth.as_ref(),
                        &handler.stderr,
                        &error,
                    );
                    let _ = fallback.close(SHUTDOWN_TIMEOUT).await;
                    handler.stderr.finish().await;
                    return Err(ConnectionFailure::handshake(diagnostic, &error));
                }
            }
        }
        Err(error) => {
            let diagnostic =
                handshake_diagnostic(&name, &transport, auth.as_ref(), &handler.stderr, &error);
            let _ = service.close(SHUTDOWN_TIMEOUT).await;
            handler.stderr.finish().await;
            return Err(ConnectionFailure::handshake(diagnostic, &error));
        }
    };
    let provider = auth
        .as_ref()
        .filter(|_| {
            matches!(&transport, McpTransport::Http { headers, .. }
            if !headers.keys().any(|name| name.eq_ignore_ascii_case("authorization")))
        })
        .map(|auth| auth.provider.clone());
    let connection = connected_transport(name, provider, metadata, handler, service);
    connection.subscribe_tools().await;
    Ok(connection)
}

fn legacy_discovery_rejection(error: &McpPeerError) -> bool {
    matches!(error, McpPeerError::DiscoveryUnsupported)
        || matches!(error, McpPeerError::Remote(remote) if matches!(remote.code(), -32601 | -32600))
        || matches!(error, McpPeerError::UncorrelatedRemote(_))
        || matches!(
            error,
            McpPeerError::Http(failure)
                if matches!(failure.as_ref(), McpHttpFailure::Status { status: 400 | 404, .. })
        )
}

#[allow(clippy::too_many_arguments)]
async fn connect_once(
    name: &str,
    config: &McpTransport,
    oauth: Option<&McpOAuthConfig>,
    provider_auth: Option<&McpProviderAuth>,
    client_auth: &McpClientAuth,
    handler: McpClientHandler,
    mode: ConnectionMode,
) -> Result<McpService, ConnectionFailure> {
    let stderr = handler.stderr.clone();
    let handler: Arc<dyn crate::peer::McpPeerHandler> = Arc::new(handler);
    let result: Result<McpService, McpError> = match config {
        McpTransport::Http { url, headers } => {
            // reqwest 0.13's no-provider feature requires an explicit default.
            // Respect an embedding host's choice, otherwise match Pi's ring backend.
            if rustls::crypto::CryptoProvider::get_default().is_none() {
                let _ = rustls::crypto::ring::default_provider().install_default();
            }
            let headers = http_headers(name, headers)?;
            let has_static_authorization = headers.contains_key(&http::header::AUTHORIZATION);
            let mut transport = HttpTransport::new(Arc::from(url.as_str())).with_headers(headers);
            if let Some(provider_auth) = provider_auth.filter(|_| !has_static_authorization) {
                let resolver =
                    client_auth
                        .provider_tokens
                        .clone()
                        .ok_or_else(|| McpError::Initialize {
                            server: name.to_string(),
                            message: "provider authentication resolver is not installed".into(),
                        })?;
                transport = transport.with_provider_auth(provider_auth.provider.clone(), resolver);
            } else if !has_static_authorization {
                let oauth_client = oauth_http_client(name, url, oauth, client_auth, mode)
                    .await
                    .map_err(|_| McpError::Initialize {
                        server: name.to_string(),
                        message: "OAuth credential state could not be loaded".into(),
                    })?;
                transport = transport.with_oauth_auth(oauth_client);
            } else {
                transport = transport.with_static_auth();
            }
            Ok(McpService::start(
                handler,
                64,
                64,
                64,
                move |channels, inbound, cancellation| {
                    transport.run(channels, inbound, cancellation)
                },
            ))
        }
        McpTransport::Stdio {
            command,
            args,
            env,
            cwd,
        } => {
            let mut transport = StdioTransport::new(command.clone(), args.clone())
                .with_env(
                    env.iter()
                        .map(|(key, value)| (key.clone(), value.clone()))
                        .collect(),
                )
                .with_stderr(stderr.clone());
            if let Some(cwd) = cwd {
                transport = transport.with_cwd(cwd.clone());
            }
            Ok(McpService::start(
                handler,
                64,
                64,
                64,
                move |channels, inbound, cancellation| {
                    transport.run(channels, inbound, cancellation)
                },
            ))
        }
    };
    if result.is_err() {
        stderr.finish().await;
    }
    result.map_err(ConnectionFailure::from)
}

fn handshake_diagnostic(
    name: &str,
    config: &McpTransport,
    provider_auth: Option<&McpProviderAuth>,
    stderr: &crate::diagnostics::StderrCapture,
    error: &McpPeerError,
) -> McpError {
    if let Some(challenge) = handshake_auth_challenge(error) {
        McpError::AuthorizationRequired(McpAuthorizationRequired {
            server: name.to_string(),
            provider: provider_auth.map(|auth| auth.provider.clone()),
            static_authorization: matches!(config, McpTransport::Http { headers, .. }
                if headers.keys().any(|key| key.eq_ignore_ascii_case("authorization"))),
            challenge: challenge.map(str::to_owned),
        })
    } else {
        McpError::Initialize {
            server: name.to_string(),
            message: stderr
                .message("handshake failed; check endpoint, credentials and server availability"),
        }
    }
}

// Auth readiness follows the actual immutable HTTP wrapper, not configured auth or token
// presence. The private backend never exposes credentials/challenges through an error chain.
fn handshake_auth_challenge(error: &McpPeerError) -> Option<Option<&str>> {
    match error {
        McpPeerError::Http(failure) => match failure.as_ref() {
            McpHttpFailure::Authentication {
                challenge,
                requires_sign_in: true,
            } => Some(challenge.as_deref()),
            _ => None,
        },
        _ => None,
    }
}

fn connected_transport(
    name: String,
    provider_auth: Option<String>,
    metadata: DiscoveryResult,
    handler: McpClientHandler,
    service: McpService,
) -> Arc<McpConnection> {
    let discovery_revision = *handler.tools_changed.borrow();
    Arc::new(McpConnection {
        name,
        provider_auth,
        metadata,
        discovery_revision,
        discovery: discovery::DiscoveryControl::default(),
        dispatch: Arc::default(),
        active_requests: Default::default(),
        draining: Default::default(),
        handler,
        peer: service.peer().clone(),
        service: Mutex::new(Some(service)),
    })
}

pub fn validate_configs(configs: &[McpServerConfig]) -> Result<(), McpError> {
    let mut names = HashSet::new();
    let mut namespaces = HashSet::new();
    for config in configs {
        let name = config.name.trim();
        if name.is_empty() {
            return Err(McpError::EmptyServerName);
        }
        if config
            .name
            .bytes()
            .any(|c| !c.is_ascii_alphanumeric() && c != b'_' && c != b'-')
        {
            return Err(McpError::InvalidServerName(config.name.clone()));
        }
        if !names.insert(name.to_string()) {
            return Err(McpError::DuplicateServerName(name.to_string()));
        }
        if !namespaces.insert(identifier_component(name)) {
            return Err(McpError::DuplicateNamespace(name.to_string()));
        }
        match &config.transport {
            McpTransport::Stdio { command, .. } if command.trim().is_empty() => {
                return Err(McpError::EmptyCommand(name.to_string()));
            }
            McpTransport::Stdio { .. } if config.oauth.is_some() || config.auth.is_some() => {
                return Err(McpError::InvalidHttp {
                    server: name.into(),
                    message: "oauth and auth are only valid for HTTP servers",
                });
            }
            McpTransport::Http { url, headers } => {
                let parsed = url::Url::parse(url).map_err(|_| McpError::InvalidHttp {
                    server: name.into(),
                    message: "expected an absolute http(s) URL",
                })?;
                if !matches!(parsed.scheme(), "http" | "https")
                    || parsed.host_str().is_none()
                    || !parsed.username().is_empty()
                    || parsed.password().is_some()
                    || parsed.fragment().is_some()
                {
                    return Err(McpError::InvalidHttp {
                        server: name.into(),
                        message: "use http(s), no URL userinfo or fragment; put authentication in headers",
                    });
                }
                http_headers(name, headers)?;
                validate_http_auth(name, &parsed, config.oauth.as_ref(), config.auth.as_ref())?;
            }
            _ => {}
        }
    }
    Ok(())
}

fn validate_http_auth(
    name: &str,
    server_url: &url::Url,
    oauth: Option<&McpOAuthConfig>,
    auth: Option<&McpProviderAuth>,
) -> Result<(), McpError> {
    let invalid = |message| McpError::InvalidHttp {
        server: name.into(),
        message,
    };
    let loopback = matches!(
        server_url.host_str(),
        Some("localhost" | "127.0.0.1" | "::1")
    );
    if let Some(auth) = auth {
        if auth.provider.trim().is_empty() {
            return Err(invalid("auth.provider must not be empty"));
        }
        if server_url.scheme() != "https" && !loopback {
            return Err(invalid("provider auth requires https or a loopback URL"));
        }
    }
    let Some(oauth) = oauth else {
        return Ok(());
    };
    if server_url.scheme() != "https" && !loopback {
        return Err(invalid("OAuth requires https or a loopback URL"));
    }
    if oauth.client_id.as_ref().is_some_and(String::is_empty) {
        return Err(invalid("oauth.clientId must not be empty"));
    }
    if oauth.callback_port == Some(0) {
        return Err(invalid("oauth.callbackPort must not be zero"));
    }
    if oauth.client_registration == Some(McpOAuthClientRegistration::Cimd)
        && (oauth.client_id.is_some() || oauth.client_name.is_some())
    {
        return Err(invalid(
            "CIMD cannot be combined with oauth.clientId or oauth.clientName",
        ));
    }
    if let Some(callback) = &oauth.callback_url {
        let callback = url::Url::parse(callback)
            .map_err(|_| invalid("oauth.callbackUrl must be a loopback http URL"))?;
        if callback.scheme() != "http"
            || !callback.username().is_empty()
            || callback.password().is_some()
            || !matches!(callback.host_str(), Some("localhost" | "127.0.0.1" | "::1"))
            || callback.query().is_some()
            || callback.fragment().is_some()
        {
            return Err(invalid("oauth.callbackUrl must be a loopback http URL"));
        }
        if oauth
            .callback_port
            .is_some_and(|port| callback.port().is_some_and(|value| value != port))
        {
            return Err(invalid("oauth callback port settings disagree"));
        }
    }
    if let Some(metadata) = &oauth.auth_server_metadata_url {
        let metadata = url::Url::parse(metadata)
            .map_err(|_| invalid("oauth auth-server metadata URL is invalid"))?;
        if !metadata.username().is_empty()
            || metadata.password().is_some()
            || metadata.fragment().is_some()
            || (metadata.scheme() != "https"
                && !(metadata.scheme() == "http"
                    && matches!(metadata.host_str(), Some("localhost" | "127.0.0.1" | "::1"))))
        {
            return Err(invalid("oauth auth-server metadata URL must be secure"));
        }
    }
    Ok(())
}

fn http_headers(
    name: &str,
    headers: &BTreeMap<String, String>,
) -> Result<HashMap<http::HeaderName, http::HeaderValue>, McpError> {
    let invalid = || McpError::InvalidHttp {
        server: name.into(),
        message: "invalid header",
    };
    let mut combined: HashMap<http::HeaderName, String> = HashMap::new();
    // HeaderName normalizes ASCII case. Preserve the caller map's representable order while
    // matching the web Headers append/fold behavior used before transport-owned setters.
    for (key, value) in headers {
        let key: http::HeaderName = key.parse().map_err(|_| invalid())?;
        if let Some(existing) = combined.get_mut(&key) {
            existing.push_str(", ");
            existing.push_str(value);
        } else {
            combined.insert(key, value.clone());
        }
    }
    combined
        .into_iter()
        .map(|(key, value)| {
            let mut value: http::HeaderValue = value.parse().map_err(|_| invalid())?;
            value.set_sensitive(true);
            Ok((key, value))
        })
        .collect()
}

struct McpToolPlugin {
    pool: McpToolSet,
    register_tool_search: bool,
}

#[pi_plugin::plugin]
impl Plugin for McpToolPlugin {
    fn id(&self) -> PluginId {
        PluginId::new("mcp")
    }

    fn register(&self, context: &mut RegisterContext<'_>) -> pi_plugin::Result<()> {
        for tool in &self.pool.inner.tools {
            context.register_tool_with_discovery(
                tool.clone(),
                ToolDiscovery {
                    origin: pi_plugin::ToolOrigin::Mcp,
                    exposure: if matches!(
                        tool.server.policy.exposure_for(&tool.remote_name),
                        McpExposure::Deferred | McpExposure::Codemode
                    ) {
                        ToolExposure::Deferred
                    } else {
                        ToolExposure::Direct
                    },
                    namespace: Some(ToolNamespace {
                        name: format!("mcp__{}", identifier_component(&tool.server.name)),
                        aliases: vec![tool.server.name.clone()],
                        description: tool.server.policy.description.clone(),
                        instructions: tool.server.connection.instructions().map(str::to_owned),
                    }),
                },
            )?;
        }
        for tool in &self.pool.inner.resource_tools {
            context.register_tool_with_discovery(tool.clone(), self.pool.resource_discovery())?;
        }
        if self.register_tool_search && self.pool.needs_tool_search() {
            context.register_tool(pi_plugin_tool_search::tool_search_tool())?;
        }
        Ok(())
    }

    async fn before_agent_start(
        &self,
        _context: AgentPluginContext,
        event: BeforeAgentStartEvent,
    ) -> Result<BeforeAgentStartPatch, PluginError> {
        Ok(self.pool.prompt_patch(event))
    }
}

struct McpTool {
    server: Arc<ConnectedServer>,
    frozen_remote: McpToolSpec,
    remote_name: String,
    descriptor: McpToolDescriptor,
    output_schema: Arc<RawValue>,
    execution_mode: ToolExecutionMode,
}

impl McpTool {
    fn new(server: Arc<ConnectedServer>, remote: McpToolSpec, name: String) -> Self {
        // Read-only hints affect scheduling only, never authorization. Unknown
        // or mutating tools must finish before subsequent calls can observe them.
        let execution_mode = if remote.read_only_hint {
            ToolExecutionMode::Parallel
        } else {
            ToolExecutionMode::Sequential
        };
        let frozen_remote = remote.clone();
        let remote_name = remote.name.clone();
        let title = remote
            .title
            .clone()
            .or_else(|| remote.annotation_title.clone())
            .filter(|title| !title.is_empty());
        let label = format!("{}/{remote_name}", server.name);
        let description = remote
            .description
            .clone()
            .map(|description| description.trim().to_string())
            .filter(|description| !description.is_empty())
            .or(title)
            .unwrap_or_else(|| format!("MCP tool {remote_name} from server {}", server.name));
        let output_schema = crate::output_schema::result_schema_raw(remote.output_schema.as_ref());
        let parameters = normalize_input_schema_raw(&remote.input_schema)
            .expect("decoded MCP input schema remains serializable");
        Self {
            descriptor: McpToolDescriptor {
                server_name: server.name.clone(),
                remote_name: remote_name.clone(),
                name,
                label,
                description,
                parameters,
            },
            server,
            frozen_remote,
            remote_name,
            output_schema,
            execution_mode,
        }
    }
}

#[async_trait]
impl Tool for McpTool {
    fn structured_output(&self, result: &ToolResult) -> Option<Arc<RawValue>> {
        // Respect hook replacement/invalidation of the typed CallToolResult.
        result.structured_content.clone()
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            output_schema: Some(self.output_schema.clone()),
            constrained_sampling: None,
            name: self.descriptor.name.clone(),
            label: self.descriptor.label.clone(),
            description: self.descriptor.description.clone(),
            parameters: self.descriptor.parameters.clone(),
            execution_mode: self.execution_mode,
            prompt_snippet: None,
            prompt_guidelines: Vec::new(),
        }
    }

    async fn execute(
        &self,
        context: ToolContext,
        _tool_call_id: ToolCallId,
        input: Arc<RawValue>,
        updates: ToolUpdateSink,
    ) -> Result<ToolResult, ToolError> {
        if !input.get().starts_with('{') {
            return Err(ToolError::InvalidArguments(
                "arguments must be a JSON object".to_string(),
            ));
        }
        let request = RawRequest::tools_call(self.remote_name.clone(), &input)
            .map_err(|error| ToolError::Execution(error.to_string()))?;
        let response = self
            .server
            .request(&context, request, &self.remote_name, &updates)
            .await
            .map_err(|error| error.into_tool_error(&self.server.name))?;
        let readable_resources = self.server.resources_visible()
            && context
                .session
                .active_tools()
                .is_ok_and(|tools| tools.iter().any(|name| name == "read_mcp_resource"));
        project_raw_result_with_resources(
            &self.server.name,
            &self.remote_name,
            response,
            readable_resources,
        )
        .map_err(|error| ToolError::Execution(error.to_string()))
    }
}

/// Keep protocol classification private while omitting endpoint/credential details from errors.
#[derive(Debug)]
pub(crate) enum McpRequestError {
    Aborted,
    Control(operation::OperationError),
    Timeout(Duration),
    Disconnected(String),
    AuthorizationRequired {
        required: McpAuthorizationRequired,
        source: Box<Self>,
    },
    Peer(McpPeerError),
}

impl McpRequestError {
    pub(crate) fn is_method_not_found(&self) -> bool {
        matches!(self, Self::Peer(McpPeerError::Remote(error)) if error.code() == -32601)
    }

    pub(crate) fn into_tool_error(self, server: &str) -> ToolError {
        match self {
            Self::Aborted | Self::Control(operation::OperationError::Cancelled) => {
                ToolError::Aborted
            }
            Self::Control(error) => ToolError::Execution(error.to_string()),
            Self::Timeout(timeout) => ToolError::Execution(format!(
                "MCP request timed out for server {server} after {} seconds without progress",
                timeout.as_secs_f64(),
            )),
            Self::Disconnected(message) => {
                ToolError::Execution(format!("MCP server {server}: {message}"))
            }
            Self::AuthorizationRequired { required, .. } => {
                ToolError::Execution(required.to_string())
            }
            Self::Peer(_) => {
                ToolError::Execution(format!("MCP request failed for server {server}"))
            }
        }
    }
}

impl ConnectedServer {
    fn resources_visible(&self) -> bool {
        self.policy.exposure != McpExposure::Hidden
            && self.connection.metadata().capabilities().resources()
    }
}

#[cfg(test)]
#[path = "client_contract_tests.rs"]
mod contract_tests;

#[cfg(test)]
mod recovery_tests;

#[cfg(test)]
mod snapshot_tests;

#[cfg(test)]
mod tests {
    use super::*;

    use axum::response::IntoResponse;
    use pi_core::json::parse_raw_value;
    use serde_json::json;
    use tokio::sync::Notify;

    #[derive(Default)]
    struct HttpFixture {
        started: Notify,
        cancelled: Notify,
        delay: Duration,
    }

    fn raw(value: Value) -> Arc<RawValue> {
        parse_raw_value(value.to_string().as_bytes()).unwrap()
    }

    async fn raw_http_server(
        name: &str,
        delay: Duration,
    ) -> (
        McpServerConfig,
        Arc<HttpFixture>,
        tokio::task::JoinHandle<()>,
    ) {
        let state = Arc::new(HttpFixture {
            delay,
            ..Default::default()
        });
        let router = axum::Router::new().route(
            "/mcp",
            axum::routing::post({
                let state = state.clone();
                move |axum::Json(request): axum::Json<Value>| {
                    let state = state.clone();
                    async move {
                        let id = &request["id"];
                        let method = request["method"].as_str().unwrap();
                        if id.is_null() {
                            if method == "notifications/cancelled" {
                                state.cancelled.notify_one();
                            }
                            return http::StatusCode::ACCEPTED.into_response();
                        }
                        let result = match method {
                            "server/discover" => json!({
                                "resultType":"server",
                                "supportedVersions":["2026-07-28"],
                                "capabilities":{"tools":{}},
                                "instructions":"  Echo server usage guidance.  ",
                                "_meta":{"io.modelcontextprotocol/serverInfo":{"name":"fixture","version":"1"}}
                            }),
                            "tools/list" => json!({"tools":[{
                                "name":"echo",
                                "description":"Echo text from a deterministic MCP server",
                                "inputSchema":{"type":"object","properties":{"text":{"type":"string"}}}
                            },{
                                "name":"wait",
                                "description":"Wait for cancellation",
                                "inputSchema":{"type":"object"}
                            }]}),
                            "tools/call" => {
                                let name = request["params"]["name"].as_str().unwrap();
                                if name == "wait" {
                                    state.started.notify_one();
                                    state.cancelled.notified().await;
                                    json!({"content":[]})
                                } else {
                                    tokio::time::sleep(state.delay).await;
                                    let text = request["params"]["arguments"]["text"]
                                        .as_str()
                                        .unwrap_or_default();
                                    json!({"content":[{"type":"text","text":text}]})
                                }
                            }
                            method => panic!("unexpected raw MCP method {method}"),
                        };
                        axum::Json(json!({"jsonrpc":"2.0","id":id,"result":result})).into_response()
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let config = McpServerConfig::http(
            name,
            format!("http://{}/mcp", listener.local_addr().unwrap()),
        );
        let task = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        (config, state, task)
    }

    fn remote_tool(name: &str) -> McpToolSpec {
        McpToolSpec::decode(raw(json!({
            "name":name,
            "description":"Raw fixture tool",
            "inputSchema":{"type":"object"}
        })))
        .unwrap()
    }

    #[tokio::test]
    async fn discovers_and_invokes_tools_over_raw_http() {
        let (config, _, task) = raw_http_server("fixture-server", Duration::ZERO).await;
        let pool = McpToolSet::connect_with_policies(vec![(config, McpServerPolicy::default())])
            .await
            .unwrap();
        let tool = pool
            .inner
            .tools
            .iter()
            .find(|tool| tool.remote_name == "echo")
            .unwrap();

        assert_eq!(tool.spec().name, "mcp__fixture_server__echo");
        assert_eq!(tool.spec().execution_mode, ToolExecutionMode::Sequential);
        let (_, signal) = pi_core::AbortHandle::new();
        let (updates, _) = ToolUpdateSink::channel();
        let result = tool
            .execute(
                ToolContext::standalone(PathBuf::from("/tmp"), signal.clone()),
                "call-1".into(),
                raw(json!({"text":"hello"})),
                updates,
            )
            .await
            .unwrap();
        assert_eq!(
            result.content,
            vec![ContentBlock::Text(TextContent::new("hello"))]
        );

        let (driver, registry) = pi_plugin::RegistriesBuilder::new()
            .register_plugins(vec![pool.plugin()])
            .unwrap();
        let tool_infos = registry.tool_infos();
        let echo = tool_infos
            .iter()
            .find(|tool| tool.spec.name == "mcp__fixture_server__echo")
            .unwrap();
        assert_eq!(
            echo.discovery
                .namespace
                .as_ref()
                .unwrap()
                .instructions
                .as_deref(),
            Some("Echo server usage guidance.")
        );
        let patch = driver
            .before_agent_start(
                &pi_core::RunId::next(),
                std::path::Path::new("/tmp"),
                &signal,
                BeforeAgentStartEvent {
                    prompt_state: None,
                    system_prompt: "base".into(),
                    input_messages: vec![],
                    active_tools: vec!["mcp__fixture_server__echo".into()],
                    provider_id: pi_core::ProviderId::new("scripted"),
                    model_id: pi_core::ModelId::new("test"),
                },
            )
            .await
            .unwrap();
        assert!(
            patch
                .system_prompt
                .unwrap()
                .contains("Echo server usage guidance.")
        );

        pool.shutdown().await.unwrap();
        task.abort();
        let _ = task.await;
    }

    #[tokio::test]
    async fn uncorrelated_discover_error_falls_back_to_legacy_initialize() {
        let router = axum::Router::new().route(
            "/mcp",
            axum::routing::post(|axum::Json(request): axum::Json<Value>| async move {
                let id = &request["id"];
                if id.is_null() {
                    return http::StatusCode::ACCEPTED.into_response();
                }
                let result = match request["method"].as_str().unwrap() {
                    "server/discover" => {
                        return axum::Json(json!({
                            "jsonrpc":"2.0",
                            "id":"server-error",
                            "error":{"code":-32602,"message":"Invalid request parameters"}
                        }))
                        .into_response();
                    }
                    "initialize" => json!({
                        "protocolVersion":"2025-03-26",
                        "capabilities":{"tools":{}},
                        "serverInfo":{"name":"legacy","version":"1"}
                    }),
                    "tools/list" => json!({"tools":[{
                        "name":"echo",
                        "inputSchema":{"type":"object"}
                    }]}),
                    "tools/call" => {
                        json!({"content":[{"type":"text","text":"legacy response"}]})
                    }
                    method => panic!("unexpected method {method}"),
                };
                axum::Json(json!({"jsonrpc":"2.0","id":id,"result":result})).into_response()
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let config = McpServerConfig::http(
            "legacy",
            format!("http://{}/mcp", listener.local_addr().unwrap()),
        );
        let task = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });

        let pool = tokio::time::timeout(Duration::from_secs(5), McpToolSet::connect(vec![config]))
            .await
            .expect("bounded legacy fallback")
            .unwrap();
        let (_, signal) = pi_core::AbortHandle::new();
        let (updates, _) = ToolUpdateSink::channel();
        let result = pool.inner.tools[0]
            .execute(
                ToolContext::standalone(PathBuf::from("/tmp"), signal),
                "call".into(),
                raw(json!({})),
                updates,
            )
            .await
            .unwrap();
        assert_eq!(
            result.content,
            vec![ContentBlock::Text(TextContent::new("legacy response"))]
        );
        pool.shutdown().await.unwrap();
        task.abort();
        let _ = task.await;
    }

    #[tokio::test]
    async fn raw_inventory_connection_does_not_retain_generation_views() {
        let (config, _, task) = raw_http_server("shared", Duration::ZERO).await;
        let policy = McpServerPolicy {
            root: Some(PathBuf::from("/tmp")),
            ..McpServerPolicy::direct()
        };
        let options = McpConnectionOptions::from(&policy);
        let next_policy = McpServerPolicy {
            timeout: Duration::from_secs(5),
            exposure: McpExposure::Hidden,
            description: Some("Next generation".into()),
            tool_exposure: vec![("echo".into(), McpExposure::Deferred)],
            ..policy.clone()
        };
        assert_eq!(options, McpConnectionOptions::from(&next_policy));
        let (connection, inventory) = connect_inventory(config, options, McpClientAuth::default())
            .await
            .unwrap();
        assert_eq!(inventory.len(), 2);
        assert!(connection.metadata().capabilities().tools());
        assert_eq!(
            connection.instructions(),
            Some("Echo server usage guidance.")
        );

        let old = ConnectedServer::new(Arc::clone(&connection), policy.clone());
        let next = ConnectedServer::new(Arc::clone(&connection), next_policy.clone());
        assert!(Arc::ptr_eq(&old.connection, &next.connection));
        let retired_view = Arc::downgrade(&old);
        drop(old);
        assert!(retired_view.upgrade().is_none());
        assert!(!connection.is_closed());

        let (_, signal) = pi_core::AbortHandle::new();
        let (updates, _) = ToolUpdateSink::channel();
        let tool = McpTool::new(
            next,
            inventory
                .iter()
                .find(|tool| tool.name == "echo")
                .unwrap()
                .clone(),
            "mcp__shared__echo".into(),
        );
        let result = tool
            .execute(
                ToolContext::standalone(PathBuf::from("/tmp"), signal),
                "call".into(),
                raw(json!({"text":"still connected"})),
                updates,
            )
            .await
            .unwrap();
        assert_eq!(
            result.content,
            vec![ContentBlock::Text(TextContent::new("still connected"))]
        );
        drop(tool);
        assert_eq!(Arc::strong_count(&connection), 1);
        connection.close().await.unwrap();
        connection.close().await.unwrap();
        assert!(connection.is_closed());
        task.abort();
        let _ = task.await;
    }

    #[tokio::test]
    async fn shared_connection_keeps_request_deadlines_on_each_view() {
        let (config, _, task) = raw_http_server("shared", Duration::from_millis(200)).await;
        let policy = McpServerPolicy::direct();
        let (connection, inventory) = connect_inventory(
            config,
            McpConnectionOptions::from(&policy),
            McpClientAuth::default(),
        )
        .await
        .unwrap();
        let remote = inventory
            .into_iter()
            .find(|tool| tool.name == "echo")
            .unwrap();
        let short = ConnectedServer::new(
            Arc::clone(&connection),
            McpServerPolicy {
                timeout: Duration::from_millis(50),
                ..Default::default()
            },
        );
        let long = ConnectedServer::new(
            Arc::clone(&connection),
            McpServerPolicy {
                timeout: Duration::from_secs(5),
                ..Default::default()
            },
        );
        let (_, signal) = pi_core::AbortHandle::new();
        let context = ToolContext::standalone(PathBuf::from("/tmp"), signal);
        let (updates, _) = ToolUpdateSink::channel();
        let short_tool = McpTool::new(short, remote.clone(), "short".into());
        let long_tool = McpTool::new(long, remote, "long".into());
        let (short_result, long_result) = tokio::join!(
            short_tool.execute(
                context.clone(),
                "short".into(),
                raw(json!({"text":"short"})),
                updates.clone(),
            ),
            long_tool.execute(context, "long".into(), raw(json!({"text":"long"})), updates,),
        );
        assert!(
            matches!(short_result, Err(ToolError::Execution(error)) if error.contains("timed out"))
        );
        assert!(long_result.is_ok());
        assert!(!connection.is_closed());
        connection.close().await.unwrap();
        task.abort();
        let _ = task.await;
    }

    #[tokio::test]
    async fn abort_cancels_the_raw_remote_request() {
        let (config, state, task) = raw_http_server("probe", Duration::ZERO).await;
        let policy = McpServerPolicy::default();
        let connection = connect_server(
            config,
            McpConnectionOptions::from(&policy),
            McpClientAuth::default(),
        )
        .await
        .unwrap();
        let server = ConnectedServer::new(connection, policy);
        let tool = McpTool::new(
            server.clone(),
            remote_tool("wait"),
            "mcp__probe__wait".into(),
        );
        let (abort, signal) = pi_core::AbortHandle::new();
        let (updates, _) = ToolUpdateSink::channel();
        let call = tokio::spawn(async move {
            tool.execute(
                ToolContext::standalone(PathBuf::from("/tmp"), signal),
                "call".into(),
                raw(json!({})),
                updates,
            )
            .await
        });
        tokio::time::timeout(Duration::from_secs(3), state.started.notified())
            .await
            .unwrap();
        abort.abort();
        assert!(matches!(call.await.unwrap(), Err(ToolError::Aborted)));
        tokio::time::timeout(Duration::from_secs(3), state.cancelled.notified())
            .await
            .unwrap();
        server.connection.close().await.unwrap();
        task.abort();
        let _ = task.await;
    }

    #[test]
    fn validates_server_identity_before_starting_processes() {
        assert!(matches!(
            validate_configs(&[McpServerConfig::stdio("", "node")]),
            Err(McpError::EmptyServerName)
        ));
        assert!(matches!(
            validate_configs(&[
                McpServerConfig::stdio("one", "node"),
                McpServerConfig::stdio("one", "node"),
            ]),
            Err(McpError::DuplicateServerName(name)) if name == "one"
        ));
    }

    #[test]
    fn caller_header_case_variants_coalesce_in_map_iteration_order() {
        let headers = BTreeMap::from([
            ("X-Order".into(), "first".into()),
            ("x-order".into(), "second".into()),
        ]);
        let headers = http_headers("test", &headers).unwrap();
        assert_eq!(headers.len(), 1);
        assert_eq!(
            headers[&http::HeaderName::from_static("x-order")],
            "first, second"
        );
    }

    #[test]
    fn http_validation_and_debug_do_not_expose_secrets() {
        for url in [
            "file:///tmp/mcp",
            "https://user:secret@example.com/mcp",
            "not a url",
        ] {
            assert!(validate_configs(&[McpServerConfig::http("test", url)]).is_err());
        }
        let config = McpServerConfig::http("test", "https://example.com/mcp?token=secret").headers(
            BTreeMap::from([("Authorization".into(), "Bearer secret".into())]),
        );
        assert!(validate_configs(std::slice::from_ref(&config)).is_ok());
        assert!(!format!("{config:?}").contains("secret"));
        for key in [
            "Host",
            "Accept",
            "Content-Type",
            "Mcp-Session-Id",
            "Mcp-Protocol-Version",
            "Last-Event-Id",
        ] {
            assert!(
                validate_configs(&[config
                    .clone()
                    .headers(BTreeMap::from([(key.into(), "secret".into()),]))])
                .is_ok()
            );
        }
        for (key, value) in [("bad header", "secret"), ("X-Custom", "secret\r\ninvalid")] {
            assert!(
                validate_configs(&[config
                    .clone()
                    .headers(BTreeMap::from([(key.into(), value.into()),]))])
                .is_err()
            );
        }
    }
}
