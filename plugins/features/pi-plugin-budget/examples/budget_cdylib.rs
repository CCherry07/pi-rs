//! Native `cdylib` build target for `pi-plugin-budget`.
//!
//! Build with:
//! `cargo check -p pi-plugin-budget --features native --example budget-cdylib`

use pi_plugin::prelude::*;
use pi_plugin::{
    BoundaryResult, InputContext, InputEvent, InputPatch, MessageEndEvent, MessageEndPatch,
    SessionBeforeCompactEvent, SessionBeforeCompactResult, SessionBeforeTreeEvent,
    SessionBeforeTreeResult, SessionCompactEvent, SessionPluginContext, SessionStartEvent,
    SessionTreeEvent, TurnEndEvent, TurnStartEvent,
};
use pi_plugin_budget::{BudgetPlugin, BudgetPluginOptions};

struct NativeBudgetPlugin(BudgetPlugin);

#[pi_plugin::native_plugin(factory, id = "pi-plugin-budget")]
impl Plugin for NativeBudgetPlugin {
    type Options = BudgetPluginOptions;

    fn prepare(context: &PrepareContext, options: Self::Options) -> PrepareResult<Option<Self>> {
        <BudgetPlugin as Plugin>::prepare(context, options).map(|opt| opt.map(Self))
    }

    fn register(&self, context: &mut RegisterContext<'_>) -> Result<()> {
        self.0.register(context)
    }

    async fn session_start(
        &self,
        context: &SessionPluginContext,
        event: &SessionStartEvent,
    ) -> std::result::Result<(), PluginError> {
        self.0.session_start(context, event).await
    }

    async fn input(
        &self,
        context: InputContext,
        event: InputEvent,
    ) -> std::result::Result<InputPatch, PluginError> {
        self.0.input(context, event).await
    }

    async fn turn_start(
        &self,
        context: AgentPluginContext,
        event: TurnStartEvent,
    ) -> std::result::Result<(), PluginError> {
        self.0.turn_start(context, event).await
    }

    async fn turn_end(
        &self,
        context: AgentPluginContext,
        event: TurnEndEvent,
    ) -> std::result::Result<BoundaryResult, PluginError> {
        self.0.turn_end(context, event).await
    }

    async fn message_end(
        &self,
        context: AgentPluginContext,
        event: MessageEndEvent,
    ) -> std::result::Result<MessageEndPatch, PluginError> {
        self.0.message_end(context, event).await
    }

    async fn session_before_compact(
        &self,
        context: &SessionPluginContext,
        event: &SessionBeforeCompactEvent,
    ) -> std::result::Result<Option<SessionBeforeCompactResult>, PluginError> {
        self.0.session_before_compact(context, event).await
    }

    async fn session_compact(
        &self,
        context: &SessionPluginContext,
        event: &SessionCompactEvent,
    ) -> std::result::Result<(), PluginError> {
        self.0.session_compact(context, event).await
    }

    async fn session_before_tree(
        &self,
        context: &SessionPluginContext,
        event: &SessionBeforeTreeEvent,
    ) -> std::result::Result<Option<SessionBeforeTreeResult>, PluginError> {
        self.0.session_before_tree(context, event).await
    }

    async fn session_tree(
        &self,
        context: &SessionPluginContext,
        event: &SessionTreeEvent,
    ) -> std::result::Result<(), PluginError> {
        self.0.session_tree(context, event).await
    }
}

#[allow(dead_code)]
fn main() {}
