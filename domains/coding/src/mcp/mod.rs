//! Coding's MCP credential adapter, session supervision cache, and dynamic extension overlays.

mod auth;
mod cache;
mod dynamic;
mod prepare;

pub(crate) use auth::McpCredentialSnapshot;
pub use auth::mcp_client_auth;
pub(crate) use cache::{McpSessionCache, McpToolSelectionBinding};
pub(crate) use dynamic::{DynamicMcpCandidate, DynamicMcpPreparation, DynamicMcpRegistry};
pub(crate) use prepare::{McpPreparationInput, prepare_generation_mcp};
