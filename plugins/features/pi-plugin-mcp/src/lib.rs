#![forbid(unsafe_code)]

//! First-party MCP integration with explicit-server and local-library entry points.
//!
//! [`McpToolSet`] connects caller-supplied configurations without reading local files
//! or registering management commands. [`McpLibrary`] manages scoped local configuration
//! and prepares a plugin with discovered tools plus `/mcp`, using the caller's trust decision.

mod auth;
pub mod config;
mod product;
mod projection;
mod runtime;
mod supervisor;

pub(crate) use auth::{credential_watch, login};
pub(crate) use config::policy;
pub(crate) use product::{directory, library, plugin};
pub(crate) use projection::{client, naming, resources, result};
pub(crate) use runtime::{
    client_handler, diagnostics, discovery, http_client, peer, protocol, service, subscription,
    transport, wire,
};

pub use supervisor::{
    McpGenerationReadiness, McpSupervisor, WeakMcpGenerationReadiness, WeakMcpSupervisor,
};

pub use auth::{
    FileMcpCredentialRepository, InMemoryMcpCredentialRepository, McpClientAuth,
    McpCredentialRepository, McpCredentialTransaction, McpOAuthCredentialStore, McpOAuthError,
    McpOAuthRedirect, McpOAuthSignIn, McpOAuthTokens, McpProviderTokenResolver,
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
