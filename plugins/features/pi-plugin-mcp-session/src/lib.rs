#![forbid(unsafe_code)]
#![warn(unreachable_pub)]

//! Pure programmable MCP session supervision, credential baselines, and dynamic server overlays.
//!
//! This crate accepts [`pi_provider::CredentialRepository`] implementations, explicit server
//! definitions, or caller-prepared [`pi_plugin_mcp::McpLibrary`] instances without owning
//! filesystem paths or `mcp.json` discovery policy.

mod auth;
mod cache;
mod dynamic;
mod prepare;

pub use auth::{
    McpCredentialSnapshot, RadiusGatewayLookup, build_mcp_client_auth, programmatic_mcp_client_auth,
};
pub use cache::{McpSessionCache, McpToolSelectionBinding};
pub use dynamic::{DynamicMcpCandidate, DynamicMcpPreparation, DynamicMcpRegistry};
pub use prepare::{
    PreparedMcpSessionGeneration, ProgrammaticMcpInput, filtered_restored_mcp_selection,
    prepare_programmatic_mcp, supervise_mcp_library,
};
