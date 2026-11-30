#![forbid(unsafe_code)]

//! First-party MCP integration with explicit-server and local-library entry points.
//!
//! [`McpToolSet`] connects caller-supplied configurations without reading local files
//! or registering management commands. [`McpLibrary`] manages scoped local configuration
//! and prepares a plugin with discovered tools plus `/mcp`, using the caller's trust decision.

mod auth;
mod client;
mod client_handler;
pub mod config;
mod credential_watch;
mod diagnostics;
mod directory;
mod http_client;
mod http_transport;
mod library;
mod login;
mod naming;
mod output_schema;
#[allow(dead_code)] // Prepared privately for the Task 11 pi-owned MCP cutover.
mod peer;
mod plugin;
mod policy;
#[allow(dead_code)] // Prepared privately for the Task 11 pi-owned MCP cutover.
mod protocol;
mod resources;
mod result;
#[allow(dead_code)] // Prepared privately for the Task 11 pi-owned MCP cutover.
mod service;
#[allow(dead_code)] // Prepared privately for the Task 11 pi-owned MCP cutover.
mod subscription;
#[allow(dead_code)] // Prepared privately for the Task 11 pi-owned MCP cutover.
mod transport;

mod supervisor;

pub use supervisor::{
    McpGenerationReadiness, McpSupervisor, WeakMcpGenerationReadiness, WeakMcpSupervisor,
};

pub use auth::{
    McpClientAuth, McpOAuthCredentialStore, McpOAuthError, McpOAuthRedirect, McpOAuthSignIn,
    McpOAuthTokens, McpProviderTokenResolver,
};
pub use client::{
    McpAuthorizationRequired, McpError, McpOAuthClientRegistration, McpOAuthConfig,
    McpProviderAuth, McpServerConfig, McpToolDescriptor, McpToolSet, McpTransport,
    validate_configs,
};
pub use credential_watch::McpCredentialWatch;
pub use library::{
    McpDocument, McpExtensionServerDefinition, McpInspection, McpLibrary, McpScope,
    McpServerDefinition, McpServerReadiness, McpServerReport, McpServerRow, McpServerState,
    PreparedMcpGeneration,
};
pub use login::{McpOAuthHost, McpOAuthLoginRequest, McpOAuthPrompt};
pub use policy::McpExposure;
