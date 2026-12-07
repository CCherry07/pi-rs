use std::any::Any;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::value::RawValue;

use super::super::types::unbound;
use super::super::{
    CompactOptions, ContextUsage, ForkOptions, NavigateTreeOptions, NewSessionOptions,
    PluginContextReplacement, PluginContextResult, PluginContextScope, SendMessageOptions,
    SendUserMessageOptions,
};
use super::types::{
    CustomEntryInput, CustomEntryReceipt, DirectCompletionRequest, EphemeralSessionOutcome,
    EphemeralSessionRequest, IsolatedFollowUpReceipt, IsolatedForkPoint, IsolatedMessageReceipt,
    IsolatedSessionId, IsolatedSessionOutcome, IsolatedSessionRequest, IsolatedSessionTurnId,
    SessionExecutionOrigin, SessionSnapshot,
};
use crate::{
    AbortSignal, AssistantMessage, CommandSpec, CustomMessageContent, CustomMessageInput, ToolSpec,
    Usage,
};

/// Publication-owned input for a session switch.
///
/// The product host retains this value across detached replacement work and
/// calls [`Self::commit`] only after the replacement is published. Dropping it
/// on cancellation or failure performs the implementation's rollback.
#[doc(hidden)]
pub trait PreparedSessionSwitch: Send {
    fn path(&self) -> &Path;

    /// Returns the host-owned prepared session resource that must be reused
    /// during replacement instead of reopening [`Self::path`].
    fn prepared_session_resource(&self) -> &(dyn Any + Send + Sync);

    /// Synchronously validates publication-owned state immediately before the
    /// prepared session becomes observable. Ordinary prepared switches have no
    /// additional state to validate.
    fn validate_publication(&self) -> PluginContextResult<()> {
        Ok(())
    }

    fn commit(self: Box<Self>);
}

/// Session and generation access implemented by the owning product layer.
#[doc(hidden)]
#[async_trait]
pub trait SessionContextAccess: Send + Sync {
    fn session_snapshot(&self) -> PluginContextResult<SessionSnapshot> {
        unbound()
    }

    fn is_idle(&self) -> PluginContextResult<bool> {
        unbound()
    }

    fn has_pending_messages(&self) -> PluginContextResult<bool> {
        unbound()
    }

    fn context_usage(&self) -> PluginContextResult<Option<ContextUsage>> {
        unbound()
    }

    fn context_budget(&self) -> PluginContextResult<Option<pi_core::ContextBudget>> {
        unbound()
    }

    fn system_prompt(&self) -> PluginContextResult<String> {
        unbound()
    }

    fn system_prompt_options(
        &self,
        _scope: PluginContextScope,
    ) -> PluginContextResult<Arc<RawValue>> {
        unbound()
    }

    fn render_system_prompt(&self, _options: Arc<RawValue>) -> PluginContextResult<String> {
        unbound()
    }

    fn session_dir(&self) -> PluginContextResult<PathBuf> {
        unbound()
    }

    fn session_id(&self) -> PluginContextResult<String> {
        unbound()
    }

    fn execution_origin(&self) -> PluginContextResult<SessionExecutionOrigin> {
        unbound()
    }

    fn session_file(&self) -> PluginContextResult<Option<PathBuf>> {
        unbound()
    }

    fn session_path(&self) -> PluginContextResult<PathBuf> {
        unbound()
    }

    fn session_leaf_id(&self) -> PluginContextResult<Option<String>> {
        unbound()
    }

    fn session_leaf_entry(&self) -> PluginContextResult<Option<Arc<RawValue>>> {
        unbound()
    }

    fn session_entry(&self, _id: &str) -> PluginContextResult<Option<Arc<RawValue>>> {
        unbound()
    }

    fn session_label(&self, _id: &str) -> PluginContextResult<Option<String>> {
        unbound()
    }

    fn session_branch(&self, _from_id: Option<&str>) -> PluginContextResult<Vec<Arc<RawValue>>> {
        unbound()
    }

    fn session_context_entries(&self) -> PluginContextResult<Vec<Arc<RawValue>>> {
        unbound()
    }

    fn session_header(&self) -> PluginContextResult<Arc<RawValue>> {
        unbound()
    }

    fn session_entries(&self) -> PluginContextResult<Vec<Arc<RawValue>>> {
        unbound()
    }

    fn session_tree(&self) -> PluginContextResult<Vec<Arc<RawValue>>> {
        unbound()
    }

    fn session_name(&self) -> PluginContextResult<Option<String>> {
        unbound()
    }

    fn active_tools(&self) -> PluginContextResult<Vec<String>> {
        unbound()
    }

    fn register_mcp_server(
        &self,
        _extension_path: String,
        _name: String,
        _config: Arc<RawValue>,
    ) -> PluginContextResult<()> {
        unbound()
    }

    fn unregister_mcp_server(
        &self,
        _extension_path: String,
        _name: String,
    ) -> PluginContextResult<()> {
        unbound()
    }

    fn tool_reaches_tools(&self, _name: &str) -> PluginContextResult<bool> {
        Ok(false)
    }

    fn all_tools(&self) -> PluginContextResult<Vec<ToolSpec>> {
        unbound()
    }

    fn all_tool_infos(&self) -> PluginContextResult<Vec<crate::ToolInfo>> {
        Ok(self
            .all_tools()?
            .into_iter()
            .map(|spec| crate::ToolInfo {
                spec,
                discovery: crate::ToolDiscovery::default(),
            })
            .collect())
    }

    fn pending_messages(&self) -> PluginContextResult<(Vec<String>, Vec<String>)> {
        Ok((Vec::new(), Vec::new()))
    }

    fn commands(&self) -> PluginContextResult<Vec<CommandSpec>> {
        unbound()
    }

    fn abort(&self) -> PluginContextResult<()> {
        unbound()
    }

    fn compact(&self, _options: CompactOptions) -> PluginContextResult<()> {
        unbound()
    }

    fn shutdown(&self) -> PluginContextResult<()> {
        unbound()
    }

    fn send_message(
        &self,
        _message: CustomMessageInput,
        _options: SendMessageOptions,
    ) -> PluginContextResult<()> {
        unbound()
    }

    fn send_user_message(
        &self,
        _content: CustomMessageContent,
        _options: SendUserMessageOptions,
    ) -> PluginContextResult<()> {
        unbound()
    }

    fn append_entries(&self, _entries: Vec<CustomEntryInput>) -> PluginContextResult<Vec<String>> {
        unbound()
    }

    fn append_entry_with_receipt(
        &self,
        _entry: CustomEntryInput,
    ) -> PluginContextResult<CustomEntryReceipt> {
        unbound()
    }

    fn append_entry(
        &self,
        custom_type: String,
        data: Option<Arc<RawValue>>,
    ) -> PluginContextResult<()> {
        self.append_entries(vec![CustomEntryInput { custom_type, data }])
            .map(|_| ())
    }

    /// Records provider-billed work that happened outside the parent message
    /// tree. Details identify the auxiliary task without projecting it into
    /// model context.
    fn record_usage(
        &self,
        _usage: Usage,
        _details: Option<Arc<RawValue>>,
    ) -> PluginContextResult<()> {
        unbound()
    }

    fn set_session_name(&self, _name: String) -> PluginContextResult<()> {
        unbound()
    }

    fn set_label(&self, _entry_id: String, _label: Option<String>) -> PluginContextResult<()> {
        unbound()
    }

    fn set_active_tools(&self, _tool_names: Vec<String>) -> PluginContextResult<()> {
        unbound()
    }

    async fn wait_for_idle(&self, _scope: PluginContextScope) -> PluginContextResult<()> {
        unbound()
    }

    async fn send_message_and_wait(
        &self,
        _scope: PluginContextScope,
        _message: CustomMessageInput,
        _options: SendMessageOptions,
    ) -> PluginContextResult<()> {
        unbound()
    }

    async fn send_user_message_and_wait(
        &self,
        _scope: PluginContextScope,
        _content: CustomMessageContent,
        _options: SendUserMessageOptions,
    ) -> PluginContextResult<()> {
        unbound()
    }

    /// Runs a tool-free completion without changing the parent session.
    async fn complete(
        &self,
        _scope: PluginContextScope,
        _request: DirectCompletionRequest,
        _signal: AbortSignal,
    ) -> PluginContextResult<AssistantMessage> {
        unbound()
    }

    async fn run_ephemeral(
        &self,
        _scope: PluginContextScope,
        _request: EphemeralSessionRequest,
        _signal: AbortSignal,
    ) -> PluginContextResult<EphemeralSessionOutcome> {
        unbound()
    }

    /// None means the parent has no persisted, forkable branch yet.
    fn isolated_fork_point(&self) -> PluginContextResult<Option<IsolatedForkPoint>> {
        unbound()
    }

    async fn launch_isolated_session(
        &self,
        _scope: PluginContextScope,
        _request: IsolatedSessionRequest,
    ) -> PluginContextResult<IsolatedSessionId> {
        unbound()
    }

    async fn wait_for_isolated_session(
        &self,
        _scope: PluginContextScope,
        _id: IsolatedSessionId,
    ) -> PluginContextResult<IsolatedSessionOutcome> {
        unbound()
    }

    async fn wait_for_isolated_session_turn(
        &self,
        _scope: PluginContextScope,
        _id: IsolatedSessionId,
        _turn_id: IsolatedSessionTurnId,
    ) -> PluginContextResult<IsolatedSessionOutcome> {
        unbound()
    }

    fn send_to_isolated_session(
        &self,
        _scope: PluginContextScope,
        _id: IsolatedSessionId,
        _content: CustomMessageContent,
    ) -> PluginContextResult<IsolatedMessageReceipt> {
        unbound()
    }

    fn send_custom_to_isolated_session(
        &self,
        _scope: PluginContextScope,
        _id: IsolatedSessionId,
        _message: CustomMessageInput,
    ) -> PluginContextResult<IsolatedMessageReceipt> {
        unbound()
    }

    async fn restore_isolated_session(
        &self,
        _scope: PluginContextScope,
        _path: PathBuf,
        _expected_session_id: String,
    ) -> PluginContextResult<IsolatedSessionId> {
        unbound()
    }

    async fn follow_up_isolated_session(
        &self,
        _scope: PluginContextScope,
        _id: IsolatedSessionId,
        _content: CustomMessageContent,
    ) -> PluginContextResult<IsolatedFollowUpReceipt> {
        unbound()
    }

    fn abort_isolated_session_turn(
        &self,
        _scope: PluginContextScope,
        _id: IsolatedSessionId,
        _turn_id: IsolatedSessionTurnId,
    ) -> PluginContextResult<()> {
        unbound()
    }

    fn abort_isolated_session(
        &self,
        _scope: PluginContextScope,
        _id: IsolatedSessionId,
    ) -> PluginContextResult<()> {
        unbound()
    }

    fn subscribe_isolated_session_progress(
        &self,
        _scope: PluginContextScope,
        _id: IsolatedSessionId,
    ) -> PluginContextResult<crate::IsolatedSessionProgressSubscription> {
        unbound()
    }

    /// Publishes or updates one plugin-owned background activity snapshot for product frontends.
    fn publish_activity(
        &self,
        _scope: PluginContextScope,
        _activity: crate::ActivitySnapshot,
    ) -> PluginContextResult<()> {
        Ok(())
    }

    /// Removes one plugin-owned background activity snapshot from product frontends.
    fn clear_activity(
        &self,
        _scope: PluginContextScope,
        _id: crate::ActivityId,
    ) -> PluginContextResult<()> {
        Ok(())
    }

    async fn new_session(
        &self,
        _scope: PluginContextScope,
        _options: NewSessionOptions,
    ) -> PluginContextResult<PluginContextReplacement> {
        unbound()
    }

    async fn fork(
        &self,
        _scope: PluginContextScope,
        _entry_id: String,
        _options: ForkOptions,
    ) -> PluginContextResult<PluginContextReplacement> {
        unbound()
    }

    async fn navigate_tree(
        &self,
        _scope: PluginContextScope,
        _target_id: String,
        _options: NavigateTreeOptions,
    ) -> PluginContextResult<bool> {
        unbound()
    }

    async fn switch_session(
        &self,
        _scope: PluginContextScope,
        _session_path: PathBuf,
    ) -> PluginContextResult<PluginContextReplacement> {
        unbound()
    }

    async fn switch_prepared_session(
        &self,
        _scope: PluginContextScope,
        _prepared: Box<dyn PreparedSessionSwitch>,
    ) -> PluginContextResult<PluginContextReplacement> {
        unbound()
    }

    async fn reload(
        &self,
        _scope: PluginContextScope,
    ) -> PluginContextResult<PluginContextReplacement> {
        unbound()
    }
}
