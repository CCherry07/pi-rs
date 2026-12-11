//! NDJSON control and live-event streaming IPC over `daemon.sock`.

pub mod client;
pub mod protocol;
pub(super) mod server;
#[cfg(test)]
mod tests;

pub use client::*;
pub use protocol::*;
