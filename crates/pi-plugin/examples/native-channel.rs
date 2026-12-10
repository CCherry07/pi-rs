//! Example external native `cdylib` ChannelPlugin using `#[pi_plugin::channel(factory, id = "fixture-channel")]`.
//!
//! Build with:
//! `cargo build -p pi-plugin --example native-channel --features native,channel`

use std::sync::Mutex;

use pi_plugin::channel::{
    ChannelCapabilities, ChannelDeliveryError, ChannelPlugin, ChannelPrincipal,
    ChannelRuntimeContext, InboundEnvelope, InboundKind, LiveProgressTarget, OutboundDelivery,
    OutboundReceipt, ReplyPolicy, RunProgressView, ThreadContextMessage, ThreadKey,
};
use pi_plugin::prelude::*;
use schemars::JsonSchema;
use serde::Deserialize;

#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
struct FixtureChannelOptions {
    #[serde(default = "default_channel_id")]
    channel_id: String,
    #[serde(default)]
    greeting: Option<String>,
    #[serde(default)]
    enabled: Option<bool>,
}

fn default_channel_id() -> String {
    "fixture-channel".to_string()
}

struct FixtureChannelPlugin {
    channel_id: String,
    greeting: Option<String>,
    delivered: Mutex<Vec<String>>,
}

#[pi_plugin::channel(factory, id = "fixture-channel")]
impl ChannelPlugin for FixtureChannelPlugin {
    type Options = FixtureChannelOptions;

    fn prepare(_context: &PrepareContext, options: Self::Options) -> PrepareResult<Option<Self>> {
        if options.enabled == Some(false) {
            return Ok(None);
        }
        if options.channel_id.trim().is_empty() {
            return Err(PrepareError::InvalidOptions(
                "channel_id must not be empty".to_string(),
            ));
        }
        Ok(Some(Self {
            channel_id: options.channel_id,
            greeting: options.greeting,
            delivered: Mutex::new(Vec::new()),
        }))
    }

    fn channel_id(&self) -> &str {
        &self.channel_id
    }

    fn capabilities(&self) -> ChannelCapabilities {
        ChannelCapabilities {
            live_progress: true,
            interactive_buttons: true,
            thread_context: true,
            attachments: false,
        }
    }

    async fn start(
        &self,
        runtime: ChannelRuntimeContext,
        cancel: AbortSignal,
    ) -> std::result::Result<(), PluginError> {
        if let Some(greeting) = &self.greeting {
            let envelope = InboundEnvelope::new(
                ThreadKey::new(&self.channel_id, "conv-boot"),
                ChannelPrincipal::new("fixture-user"),
                InboundKind::Prompt {
                    text: greeting.clone(),
                    attachments: Vec::new(),
                    workspace_hint: None,
                    reply_policy: ReplyPolicy::Conversational,
                },
            );
            runtime
                .admit(envelope)
                .await
                .map_err(|error| PluginError::Failure(error.to_string()))?;
        }
        cancel.wait().await;
        Ok(())
    }

    async fn deliver(
        &self,
        item: OutboundDelivery,
        signal: AbortSignal,
    ) -> std::result::Result<OutboundReceipt, ChannelDeliveryError> {
        if signal.is_aborted() {
            return Err(ChannelDeliveryError::Aborted);
        }
        let mut delivered = self
            .delivered
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        delivered.push(item.body);
        let msg_id = format!("fixture-msg-{}", delivered.len());
        Ok(OutboundReceipt::with_message_id(msg_id))
    }

    async fn update_live_progress(
        &self,
        _target: &LiveProgressTarget,
        _snapshot: &RunProgressView,
        signal: AbortSignal,
    ) -> std::result::Result<(), ChannelDeliveryError> {
        if signal.is_aborted() {
            return Err(ChannelDeliveryError::Aborted);
        }
        Ok(())
    }

    async fn read_thread_context(
        &self,
        thread: &ThreadKey,
        limit: usize,
        signal: AbortSignal,
    ) -> std::result::Result<Vec<ThreadContextMessage>, ChannelDeliveryError> {
        if signal.is_aborted() {
            return Err(ChannelDeliveryError::Aborted);
        }
        let delivered = self
            .delivered
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(delivered
            .iter()
            .rev()
            .take(limit)
            .enumerate()
            .map(|(idx, text)| ThreadContextMessage {
                external_message_id: format!("{}:ctx:{idx}", thread.conversation_id),
                sender: ChannelPrincipal::new("assistant"),
                text: text.clone(),
                timestamp_ms: None,
            })
            .collect())
    }
}
