//! Deterministic in-memory test adapter for [`ExternalMemoryProvider`].

use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};

use super::port::{
    ExternalMemoryProvider, ExternalToolSpec, PreCompressPayload, PrefetchInput, ProviderError,
    ProviderInitContext, SessionEndPayload, TurnSyncPayload,
};

pub(crate) struct FakeExternalProvider {
    pub(crate) id: String,
    pub(crate) system_block: Option<String>,
    pub(crate) prefetch_response: Option<String>,
    pub(crate) prefetch_delay: Duration,
    pub(crate) fail_init: bool,
    pub(crate) fail_prefetch: bool,
    pub(crate) fail_sync: bool,
    pub(crate) tools: Vec<ExternalToolSpec>,
    pub(crate) calls: Mutex<Vec<String>>,
}

impl Default for FakeExternalProvider {
    fn default() -> Self {
        Self {
            id: "fake-memory".to_string(),
            system_block: None,
            prefetch_response: None,
            prefetch_delay: Duration::ZERO,
            fail_init: false,
            fail_prefetch: false,
            fail_sync: false,
            tools: Vec::new(),
            calls: Mutex::new(Vec::new()),
        }
    }
}

impl FakeExternalProvider {
    pub(crate) fn calls(&self) -> Vec<String> {
        self.calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn record(&self, event: impl Into<String>) {
        self.calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(event.into());
    }
}

#[async_trait]
impl ExternalMemoryProvider for FakeExternalProvider {
    fn id(&self) -> &str {
        &self.id
    }

    fn tool_specs(&self) -> Vec<ExternalToolSpec> {
        self.tools.clone()
    }

    async fn initialize(&self, ctx: &ProviderInitContext) -> Result<(), ProviderError> {
        self.record(format!("initialize:{}", ctx.session_id));
        if self.fail_init {
            return Err(ProviderError::Unavailable("simulated init failure".into()));
        }
        Ok(())
    }

    async fn system_prompt_block(&self) -> Result<Option<String>, ProviderError> {
        self.record("system_prompt_block");
        Ok(self.system_block.clone())
    }

    async fn prefetch(&self, input: &PrefetchInput) -> Result<Option<String>, ProviderError> {
        self.record(format!("prefetch:{}", input.user_prompt));
        if !self.prefetch_delay.is_zero() {
            tokio::time::sleep(self.prefetch_delay).await;
        }
        if self.fail_prefetch {
            return Err(ProviderError::Transport("simulated prefetch error".into()));
        }
        Ok(self.prefetch_response.clone())
    }

    async fn sync_turn(&self, payload: &TurnSyncPayload) -> Result<(), ProviderError> {
        self.record(format!(
            "sync_turn:{}|{}",
            payload.user_message, payload.assistant_message
        ));
        if self.fail_sync {
            return Err(ProviderError::Transport("simulated sync error".into()));
        }
        Ok(())
    }

    async fn on_pre_compress(&self, payload: &PreCompressPayload) -> Result<(), ProviderError> {
        self.record(format!("pre_compress:{}", payload.message_count));
        Ok(())
    }

    async fn on_session_end(&self, payload: &SessionEndPayload) -> Result<(), ProviderError> {
        self.record(format!("session_end:{}", payload.reason));
        Ok(())
    }

    async fn call_tool(&self, name: &str, args: Value) -> Result<Value, ProviderError> {
        self.record(format!("tool:{name}"));
        if !self.tools.iter().any(|tool| tool.name == name) {
            return Err(ProviderError::ToolNotFound(name.to_string()));
        }
        Ok(json!({
            "provider": self.id,
            "tool": name,
            "echo": args
        }))
    }

    async fn shutdown(&self) -> Result<(), ProviderError> {
        self.record("shutdown");
        Ok(())
    }
}
