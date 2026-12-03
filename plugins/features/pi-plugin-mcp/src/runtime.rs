//! Pi-owned MCP protocol framing, correlation, discovery, transports, and diagnostics.

pub(crate) mod client_handler;
pub(crate) mod diagnostics;
pub(crate) mod discovery;
#[cfg(test)]
mod discovery_cutover_tests;
pub(crate) mod http_client;
pub(crate) mod peer;
pub(crate) mod protocol;
pub(crate) mod service;
pub(crate) mod subscription;
pub(crate) mod transport;
pub(crate) mod wire;
