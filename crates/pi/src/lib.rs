#![forbid(unsafe_code)]
#![warn(unreachable_pub)]

//! Single-crate, pure programmable Rust SDK for building AI agents on the Pi runtime.
//!
//! Inspired by `rig`'s client-and-agent builder ergonomics while preserving Pi's
//! immutable generation-based plugin architecture, v4 session tree, and pluggable
//! [`SessionJournalBackend`] persistence ports.
//!
//! By default, every client and session in this crate is **diskless and isolated**:
//! no `.pi/` directories are scanned, no `.jsonl` files are written, and no ambient
//! OS environment variables are read unless explicitly requested (e.g. `Client::from_env()`).

extern crate self as pi;

mod agent;
mod error;
mod harness;
pub mod providers;
mod tool;

pub use agent::{
    Agent, AgentBuilder, AgentSessionHandle, IntoModelSelection, PromptResponse, SessionBuilder,
};
pub use error::PiError;
pub use harness::{AgentHarness, AgentHarnessBuilder, GenerationBuilder};
pub use pi_core::{
    Environment, EnvironmentBuilder, ModelId, ModelSelection, ProviderId, ThinkingLevel, Usage,
};
pub use pi_macros::tool;
pub use pi_plugin::{Plugin, ProviderPlugin, Tool, ToolContext, ToolError, ToolResult};
pub use pi_provider::{
    CredentialRepository, CredentialStore, EnvLookup, ReqwestTransportConfig, StoredCredential,
    map_env_lookup, process_env_lookup,
};
pub use pi_runtime::{
    PreparedSystemPrompt, PromptContext, PromptOutput, SystemPrompt, SystemPromptFactory,
    SystemPromptRenderer,
};
pub use pi_session::{
    AgentSessionOptions, AllocatedSessionTarget, CreateSessionOptions, ForkRollbackGuard,
    HistoryError, InMemorySessionRepository, LoadedSessionJournal, MultiSessionManager,
    MultiSessionManagerError, NewSessionAllocationRequest, OpenSessionOptions, PiSession,
    PromptOutcome, RepositorySessionFactory, SessionBackendFactory, SessionBackendSpec,
    SessionGenerationFactory, SessionGenerationOverlay, SessionGenerationRequest, SessionHeader,
    SessionInput, SessionJournalBackend, SessionObservation, SessionPersistenceConfig,
    SessionPersistenceSnapshot, SessionRepository, SessionResetReason, SessionSource, SessionStore,
    SessionSummary, SessionUpdate, SessionVersion, StagedSessionFork,
};
pub use tool::{IntoToolFactory, IntoToolOutput, Json, ToolFn};

/// Low-level foundational protocol and message types for custom domain hosts.
pub mod core {
    pub use pi_core::*;
}

/// Low-level plugin contracts, contexts, and registries for custom domain hosts.
pub mod plugin {
    pub use pi_plugin::*;
}

/// Vendor-neutral transport, SSE, OAuth, and credential repository primitives.
pub mod provider {
    pub use pi_provider::*;
}

/// Low-level runtime generation primitives and queue modes for custom domain hosts.
pub mod runtime {
    pub use pi_agent::{AgentOptions, QueueMode};
    pub use pi_runtime::*;
}

/// Low-level session management, compaction, shell, and recovery ports for custom domain hosts.
pub mod session {
    pub use pi_session::*;
}

#[cfg(feature = "skills")]
pub mod skills {
    pub use pi_plugin_skills::*;
}

#[cfg(feature = "prompts")]
pub mod prompts {
    pub use pi_plugin_prompts::*;
}

#[cfg(feature = "subagents")]
pub mod subagents {
    pub use pi_plugin_subagents::*;
}

#[cfg(feature = "tool-images")]
pub mod tool_images {
    pub use pi_plugin_tool_images::*;
}

#[cfg(feature = "skills")]
pub use pi_plugin_skills::SkillInfo as Skill;

#[cfg(feature = "prompts")]
pub use pi_plugin_prompts::PromptTemplate;

#[cfg(feature = "subagents")]
pub use pi_plugin_subagents::{SubagentProfile, SubagentRuntime, SystemPromptMode};

pub mod prelude {
    #[cfg(feature = "prompts")]
    pub use crate::PromptTemplate;
    #[cfg(feature = "skills")]
    pub use crate::Skill;
    #[cfg(feature = "subagents")]
    pub use crate::SubagentProfile;
    pub use crate::{
        Agent, AgentBuilder, AgentSessionHandle, Environment, HistoryError, IntoModelSelection,
        Json, PiError, PromptResponse, SessionHeader, SessionJournalBackend, ThinkingLevel,
        ToolContext, ToolFn, ToolResult,
    };
}

#[doc(hidden)]
pub mod __macro_support {
    pub use async_trait::async_trait;
    pub use pi_core::{ToolCallId, ToolExecutionMode, ToolResult, ToolSpec};
    pub use pi_plugin::{Tool, ToolContext, ToolError, ToolUpdateSink};
    pub use serde_json::value::RawValue;

    pub use crate::tool::{EmptyToolArgs, IntoToolOutput, build_tool_spec, parse_tool_args};
}
