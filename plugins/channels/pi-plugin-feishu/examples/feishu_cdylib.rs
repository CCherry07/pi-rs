//! Native `cdylib` build target for `pi-plugin-feishu`.
//!
//! Build with:
//! `cargo build -p pi-plugin-feishu --features native --example feishu-cdylib`

use pi_plugin::channel::{
    ChannelCapabilities, ChannelDeliveryError, ChannelPlugin, ChannelRuntimeContext,
    LiveProgressTarget, OutboundDelivery, OutboundReceipt, RunProgressView, ThreadContextMessage,
    ThreadKey,
};
use pi_plugin::prelude::*;
use pi_plugin_feishu::{FeishuChannelPlugin, FeishuOptions};

struct NativeFeishuChannelPlugin(FeishuChannelPlugin);

#[pi_plugin::channel(factory, id = "pi-plugin-feishu")]
impl ChannelPlugin for NativeFeishuChannelPlugin {
    type Options = FeishuOptions;

    fn prepare(context: &PrepareContext, options: Self::Options) -> PrepareResult<Option<Self>> {
        <FeishuChannelPlugin as ChannelPlugin>::prepare(context, options).map(|opt| opt.map(Self))
    }

    fn channel_id(&self) -> &str {
        self.0.channel_id()
    }

    fn capabilities(&self) -> ChannelCapabilities {
        self.0.capabilities()
    }

    async fn start(
        &self,
        runtime: ChannelRuntimeContext,
        cancel: AbortSignal,
    ) -> std::result::Result<(), PluginError> {
        self.0.start(runtime, cancel).await
    }

    async fn deliver(
        &self,
        item: OutboundDelivery,
        signal: AbortSignal,
    ) -> std::result::Result<OutboundReceipt, ChannelDeliveryError> {
        self.0.deliver(item, signal).await
    }

    async fn update_live_progress(
        &self,
        target: &LiveProgressTarget,
        snapshot: &RunProgressView,
        signal: AbortSignal,
    ) -> std::result::Result<(), ChannelDeliveryError> {
        self.0.update_live_progress(target, snapshot, signal).await
    }

    async fn read_thread_context(
        &self,
        thread: &ThreadKey,
        limit: usize,
        signal: AbortSignal,
    ) -> std::result::Result<Vec<ThreadContextMessage>, ChannelDeliveryError> {
        self.0.read_thread_context(thread, limit, signal).await
    }
}
