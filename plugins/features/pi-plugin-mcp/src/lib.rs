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
mod discovery;
#[cfg(test)]
mod discovery_cutover_tests;
mod http_client;
#[cfg(test)]
mod http_transport;
mod library;
mod login;
mod naming;
mod output_schema;
mod peer;
mod plugin;
mod policy;
mod protocol;
mod resources;
mod result;
mod service;
mod subscription;
mod transport;
mod wire;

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
