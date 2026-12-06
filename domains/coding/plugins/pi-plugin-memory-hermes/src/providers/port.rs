//! Hexagonal Port trait and DTOs for optional external memory providers
//! (Honcho, Mem0, Hindsight, Holographic, etc.), aligned with Hermes's
//! `MemoryProvider` lifecycle contract.

use std::path::PathBuf;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, thiserror::Error)]
pub enum ProviderError {
    #[error("external memory provider unavailable: {0}")]
    Unavailable(String),
    #[error("external memory provider transport error: {0}")]
    Transport(String),
    #[error("external memory provider returned invalid response: {0}")]
    InvalidResponse(String),
    #[error("external memory provider tool not found: {0}")]
    ToolNotFound(String),
    #[error("external memory provider operation timed out")]
    Timeout,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderInitContext {
    pub session_id: String,
    pub cwd: PathBuf,
    pub agent_dir: PathBuf,
    pub is_subagent: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PrefetchInput {
    pub session_id: String,
    pub user_prompt: String,
    pub cwd: PathBuf,
    pub is_subagent: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnSyncPayload {
    pub session_id: String,
    pub user_message: String,
    pub assistant_message: String,
    pub cwd: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PreCompressPayload {
    pub session_id: String,
    pub cwd: PathBuf,
    pub message_count: usize,
    pub recent_messages: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionEndPayload {
    pub session_id: String,
    pub cwd: PathBuf,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExternalToolSpec {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub description: String,
    pub parameters: Value,
}

/// Optional external memory provider port coordinated alongside the built-in
/// Hermes Tier 1/Tier 2 memory system.
///
/// Implementations must be thread-safe (`Send + Sync`). All lifecycle hooks are
/// invoked fail-open and bounded by `MemoryCoordinator` timeouts.
#[async_trait]
pub trait ExternalMemoryProvider: Send + Sync {
    /// Stable identifier for this provider (used in prompt fencing & diagnostics).
    fn id(&self) -> &str;

    /// Static tool declarations registered into the Pi generation during `register()`.
    fn tool_specs(&self) -> Vec<ExternalToolSpec> {
        Vec::new()
    }

    /// Initialize provider state at session start.
    async fn initialize(&self, _ctx: &ProviderInitContext) -> Result<(), ProviderError> {
        Ok(())
    }

    /// Optional static/session-level system prompt context block (frozen for the session).
    async fn system_prompt_block(&self) -> Result<Option<String>, ProviderError> {
        Ok(None)
    }

    /// Per-turn recall prefetch executed before the model request (bounded, fail-open).
    async fn prefetch(&self, _input: &PrefetchInput) -> Result<Option<String>, ProviderError> {
        Ok(None)
    }

    /// Asynchronous post-turn synchronization invoked after a user turn settles.
    async fn sync_turn(&self, _payload: &TurnSyncPayload) -> Result<(), ProviderError> {
        Ok(())
    }

    /// Pre-compaction hook invoked before session compaction discards older context.
    async fn on_pre_compress(&self, _payload: &PreCompressPayload) -> Result<(), ProviderError> {
        Ok(())
    }

    /// Session shutdown hook invoked before final teardown.
    async fn on_session_end(&self, _payload: &SessionEndPayload) -> Result<(), ProviderError> {
        Ok(())
    }

    /// Invoke one of the tools declared in [`Self::tool_specs`].
    async fn call_tool(&self, name: &str, _args: Value) -> Result<Value, ProviderError> {
        Err(ProviderError::ToolNotFound(name.to_string()))
    }

    /// Final resource cleanup invoked on session shutdown.
    async fn shutdown(&self) -> Result<(), ProviderError> {
        Ok(())
    }
}
