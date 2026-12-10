//! Session and generation-scoped capabilities exposed to plugins.

mod access;
mod types;

pub use access::{PreparedSessionSwitch, SessionContextAccess};
pub use types::{
    CustomEntryInput, CustomEntryReceipt, DirectCompletionRequest, EphemeralCompactionOptions,
    EphemeralSessionOutcome, EphemeralSessionRequest, EphemeralSessionStatus, IsolatedContextMode,
    IsolatedFollowUp, IsolatedFollowUpReceipt, IsolatedForkPoint, IsolatedMessageDelivery,
    IsolatedMessageReceipt, IsolatedSessionHandle, IsolatedSessionId, IsolatedSessionOptions,
    IsolatedSessionOutcome, IsolatedSessionRequest, IsolatedSessionTurnHandle,
    IsolatedSessionTurnId, SessionEntryKind, SessionEntryView, SessionExecutionOrigin,
    SessionSnapshot,
};

use std::path::PathBuf;
use std::sync::Arc;

use serde_json::value::RawValue;

use super::{
    CompactOptions, ContextUsage, ForkOptions, NavigateTreeOptions, NewSessionOptions,
    PluginContextError, PluginContextHandle, PluginContextReplacement, PluginContextResult,
    SendMessageOptions, SendUserMessageOptions,
};
use crate::{
    AbortSignal, AssistantMessage, CommandSpec, CustomMessageContent, CustomMessageInput, ToolSpec,
    Usage,
};

/// Current-session capabilities exposed to ordinary callbacks.
///
/// Storage-specific entry variants remain erased at the core seam; their
/// concrete implementation stays in `pi-session`.
#[derive(Clone)]
pub struct SessionContext {
    handle: PluginContextHandle,
}

/// Current-session capabilities exposed to command callbacks.
#[derive(Clone)]
pub struct CommandSessionContext {
    handle: PluginContextHandle,
}

macro_rules! impl_session_context {
    ($context:ident) => {
        impl $context {
            pub(super) fn from_handle(handle: PluginContextHandle) -> Self {
                Self { handle }
            }

            #[doc(hidden)]
            pub fn handle_for_adapter(&self) -> PluginContextHandle {
                self.handle.clone()
            }

            pub fn env(&self) -> &crate::Environment {
                self.handle.env()
            }

            /// Captures identity and history once for coherent, typed reads.
            pub fn snapshot(&self) -> PluginContextResult<SessionSnapshot> {
                self.handle.access()?.session_snapshot()
            }

            pub fn directory(&self) -> PluginContextResult<PathBuf> {
                self.handle.access()?.session_dir()
            }

            pub fn id(&self) -> PluginContextResult<String> {
                self.handle.access()?.session_id()
            }

            pub fn execution_origin(&self) -> PluginContextResult<SessionExecutionOrigin> {
                self.handle.access()?.execution_origin()
            }

            pub fn file(&self) -> PluginContextResult<Option<PathBuf>> {
                self.handle.access()?.session_file()
            }

            /// Returns the intended session path, including before lazy first-message materialization.
            pub fn path(&self) -> PluginContextResult<PathBuf> {
                self.handle.access()?.session_path()
            }

            pub fn leaf_id(&self) -> PluginContextResult<Option<String>> {
                self.handle.access()?.session_leaf_id()
            }

            pub fn leaf_entry(&self) -> PluginContextResult<Option<Arc<RawValue>>> {
                self.handle.access()?.session_leaf_entry()
            }

            pub fn entry(&self, id: impl AsRef<str>) -> PluginContextResult<Option<Arc<RawValue>>> {
                self.handle.access()?.session_entry(id.as_ref())
            }

            pub fn label(&self, id: impl AsRef<str>) -> PluginContextResult<Option<String>> {
                self.handle.access()?.session_label(id.as_ref())
            }

            pub fn branch(
                &self,
                from_id: Option<String>,
            ) -> PluginContextResult<Vec<Arc<RawValue>>> {
                self.handle.access()?.session_branch(from_id.as_deref())
            }

            pub fn context_entries(&self) -> PluginContextResult<Vec<Arc<RawValue>>> {
                self.handle.access()?.session_context_entries()
            }

            pub fn header(&self) -> PluginContextResult<Arc<RawValue>> {
                self.handle.access()?.session_header()
            }

            pub fn entries(&self) -> PluginContextResult<Vec<Arc<RawValue>>> {
                self.handle.access()?.session_entries()
            }

            pub fn tree(&self) -> PluginContextResult<Vec<Arc<RawValue>>> {
                self.handle.access()?.session_tree()
            }

            pub fn name(&self) -> PluginContextResult<Option<String>> {
                self.handle.access()?.session_name()
            }

            pub fn active_tools(&self) -> PluginContextResult<Vec<String>> {
                self.handle.access()?.active_tools()
            }

            /// Replaces the active selection through the host's ordinary session mutation path.
            pub fn set_active_tools(&self, tools: Vec<String>) -> PluginContextResult<()> {
                self.handle.access()?.set_active_tools(tools)
            }

            /// Whether the current generation has a capable, execution-allowed entry point.
            pub fn tool_reaches_tools(&self, name: &str) -> PluginContextResult<bool> {
                self.handle.access()?.tool_reaches_tools(name)
            }

            pub fn tools(&self) -> PluginContextResult<Vec<ToolSpec>> {
                self.handle.access()?.all_tools()
            }

            pub fn tool_infos(&self) -> PluginContextResult<Vec<crate::ToolInfo>> {
                self.handle.access()?.all_tool_infos()
            }

            pub fn commands(&self) -> PluginContextResult<Vec<CommandSpec>> {
                self.handle.access()?.commands()
            }

            pub fn is_idle(&self) -> PluginContextResult<bool> {
                self.handle.access()?.is_idle()
            }

            pub fn has_pending_messages(&self) -> PluginContextResult<bool> {
                self.handle.access()?.has_pending_messages()
            }

            /// Returns queued `(steering, follow_up)` user messages currently pending in the session.
            pub fn pending_messages(&self) -> PluginContextResult<(Vec<String>, Vec<String>)> {
                self.handle.access()?.pending_messages()
            }

            pub fn abort(&self) -> PluginContextResult<()> {
                self.handle.access()?.abort()
            }

            pub fn shutdown(&self) -> PluginContextResult<()> {
                self.handle.access()?.shutdown()
            }

            pub fn context_usage(&self) -> PluginContextResult<Option<ContextUsage>> {
                self.handle.access()?.context_usage()
            }

            /// Returns the latest model request's estimated context breakdown, if available.
            pub fn context_budget(&self) -> PluginContextResult<Option<pi_core::ContextBudget>> {
                self.handle.access()?.context_budget()
            }

            pub fn compact(&self, options: CompactOptions) -> PluginContextResult<()> {
                self.handle.access()?.compact(options)
            }

            /// Delivers a custom message through the session's live queue or next-run dispatcher.
            pub fn send_message(
                &self,
                message: CustomMessageInput,
                options: SendMessageOptions,
            ) -> PluginContextResult<()> {
                self.handle.access()?.send_message(message, options)
            }

            /// Appends an extension-defined entry to the canonical session
            /// journal without projecting it into provider context.
            pub fn append_entry(
                &self,
                custom_type: impl Into<String>,
                data: Option<Arc<RawValue>>,
            ) -> PluginContextResult<()> {
                self.handle.access()?.append_entry(custom_type.into(), data)
            }

            /// Appends an extension-defined entry and returns its committed journal identity and sequence.
            pub fn append_entry_with_receipt(
                &self,
                custom_type: impl Into<String>,
                data: Option<Arc<RawValue>>,
            ) -> PluginContextResult<CustomEntryReceipt> {
                self.handle
                    .access()?
                    .append_entry_with_receipt(CustomEntryInput {
                        custom_type: custom_type.into(),
                        data,
                    })
            }

            /// Appends one durable ordered batch of extension-defined entries.
            pub fn append_entries(
                &self,
                entries: Vec<CustomEntryInput>,
            ) -> PluginContextResult<Vec<String>> {
                self.handle.access()?.append_entries(entries)
            }

            /// Adds out-of-band billed work to the session usage ledger
            /// without adding a message to the conversation tree.
            pub fn record_usage(
                &self,
                usage: Usage,
                details: Option<Arc<RawValue>>,
            ) -> PluginContextResult<()> {
                self.handle.access()?.record_usage(usage, details)
            }

            pub fn system_prompt(&self) -> PluginContextResult<String> {
                self.handle.access()?.system_prompt()
            }

            /// Runs a tool-free provider completion without changing this
            /// session's transcript or emitting Agent lifecycle events.
            pub async fn complete(
                &self,
                request: DirectCompletionRequest,
                signal: AbortSignal,
            ) -> PluginContextResult<AssistantMessage> {
                let access = self.handle.access()?;
                access.complete(self.handle.scope(), request, signal).await
            }

            /// Runs a bounded ephemeral session without acquiring a managed
            /// session slot. Safe to await from compaction/shutdown hooks.
            pub async fn run_ephemeral(
                &self,
                request: EphemeralSessionRequest,
                signal: AbortSignal,
            ) -> PluginContextResult<EphemeralSessionOutcome> {
                self.handle
                    .access()?
                    .run_ephemeral(self.handle.scope(), request, signal)
                    .await
            }

            /// Capture the effective branch cutoff without launching a child.
            pub fn isolated_fork_point(&self) -> PluginContextResult<Option<IsolatedForkPoint>> {
                self.handle.access()?.isolated_fork_point()
            }

            /// Launches an independent session without replacing the current one.
            pub async fn launch_isolated_session(
                &self,
                request: IsolatedSessionRequest,
            ) -> PluginContextResult<IsolatedSessionHandle> {
                let access = self.handle.access()?;
                let id = access
                    .launch_isolated_session(self.handle.scope(), request)
                    .await?;
                Ok(IsolatedSessionHandle::new(id, self.handle.clone()))
            }

            /// Reattaches a persisted direct child as an idle managed isolated session.
            pub async fn restore_isolated_session(
                &self,
                path: impl Into<PathBuf>,
                expected_session_id: impl Into<String>,
            ) -> PluginContextResult<IsolatedSessionHandle> {
                let access = self.handle.access()?;
                let id = access
                    .restore_isolated_session(
                        self.handle.scope(),
                        path.into(),
                        expected_session_id.into(),
                    )
                    .await?;
                Ok(IsolatedSessionHandle::new(id, self.handle.clone()))
            }

            /// Reconstructs a control handle for an isolated session that the
            /// host has already attached to this owner.
            ///
            /// The handle carries no authority by itself: every operation is
            /// still checked by the host against the current owning session.
            #[doc(hidden)]
            pub fn isolated_session_handle(&self, id: IsolatedSessionId) -> IsolatedSessionHandle {
                IsolatedSessionHandle::new(id, self.handle.clone())
            }

            /// Publishes or updates a semantic background activity for frontends (TUI/RPC/ACP/GUI).
            pub fn publish_activity(
                &self,
                activity: crate::ActivitySnapshot,
            ) -> PluginContextResult<()> {
                self.handle
                    .access()?
                    .publish_activity(self.handle.scope(), activity)
            }

            /// Removes a previously published background activity.
            pub fn clear_activity(
                &self,
                id: impl Into<crate::ActivityId>,
            ) -> PluginContextResult<()> {
                self.handle
                    .access()?
                    .clear_activity(self.handle.scope(), id.into())
            }
        }
    };
}

impl_session_context!(SessionContext);
impl_session_context!(CommandSessionContext);

impl CommandSessionContext {
    pub fn system_prompt_options(&self) -> PluginContextResult<Arc<RawValue>> {
        self.handle
            .access()?
            .system_prompt_options(self.handle.scope())
    }

    pub async fn wait_for_idle(&self) -> PluginContextResult<()> {
        let access = self.handle.access()?;
        access.wait_for_idle(self.handle.scope()).await
    }

    pub async fn create(
        &self,
        options: NewSessionOptions,
    ) -> PluginContextResult<SessionReplacement> {
        let access = self.handle.access()?;
        let replacement = access.new_session(self.handle.scope(), options).await?;
        Self::replace(replacement)
    }

    pub async fn fork(
        &self,
        entry_id: impl Into<String>,
        options: ForkOptions,
    ) -> PluginContextResult<SessionReplacement> {
        let access = self.handle.access()?;
        let replacement = access
            .fork(self.handle.scope(), entry_id.into(), options)
            .await?;
        Self::replace(replacement)
    }

    pub async fn navigate(
        &self,
        target_id: impl Into<String>,
        options: NavigateTreeOptions,
    ) -> PluginContextResult<bool> {
        let access = self.handle.access()?;
        access
            .navigate_tree(self.handle.scope(), target_id.into(), options)
            .await
    }

    pub async fn switch(
        &self,
        session_path: impl Into<PathBuf>,
    ) -> PluginContextResult<SessionReplacement> {
        let access = self.handle.access()?;
        let replacement = access
            .switch_session(self.handle.scope(), session_path.into())
            .await?;
        Self::replace(replacement)
    }

    /// Switches through a publication-owned prepared source.
    ///
    /// This is reserved for first-party adapters that stage durable state and
    /// need the manager's complete-on-drop transaction to own its rollback.
    #[doc(hidden)]
    pub async fn switch_prepared(
        &self,
        prepared: Box<dyn PreparedSessionSwitch>,
    ) -> PluginContextResult<SessionReplacement> {
        let access = self.handle.access()?;
        let replacement = access
            .switch_prepared_session(self.handle.scope(), prepared)
            .await?;
        Self::replace(replacement)
    }

    /// Rebuilds the product generation and returns capabilities bound to it.
    ///
    /// The current command context retires as part of the replacement. Use
    /// the returned context for every operation after this call.
    pub async fn reload(&self) -> PluginContextResult<ReplacedSessionContext> {
        let access = self.handle.access()?;
        let replacement = access.reload(self.handle.scope()).await?;
        if replacement.cancelled {
            return Err(PluginContextError::Failed(
                "session reload unexpectedly reported cancellation".to_string(),
            ));
        }
        let handle = replacement.context.ok_or_else(|| {
            PluginContextError::Failed(
                "session reload did not return a product context".to_string(),
            )
        })?;
        Ok(ReplacedSessionContext::new(handle))
    }

    fn replace(replacement: PluginContextReplacement) -> PluginContextResult<SessionReplacement> {
        if replacement.cancelled {
            Ok(SessionReplacement::Cancelled)
        } else {
            let handle = replacement.context.ok_or_else(|| {
                PluginContextError::Failed(
                    "session replacement did not return a product context".to_string(),
                )
            })?;
            Ok(SessionReplacement::Replaced(ReplacedSessionContext::new(
                handle,
            )))
        }
    }
}

/// Fresh product capabilities bound to a successfully replaced session.
#[derive(Clone)]
pub struct ReplacedSessionContext {
    pub session: CommandSessionContext,
    pub models: super::CommandModelsContext,
    pub ui: super::UiContext,
    handle: PluginContextHandle,
}

impl ReplacedSessionContext {
    pub(super) fn new(handle: PluginContextHandle) -> Self {
        Self {
            session: CommandSessionContext::from_handle(handle.clone()),
            models: super::CommandModelsContext::from_handle(handle.clone()),
            ui: super::UiContext::new(handle.clone()),
            handle,
        }
    }

    pub async fn send_message(
        &self,
        message: CustomMessageInput,
        options: SendMessageOptions,
    ) -> PluginContextResult<()> {
        let access = self.handle.access()?;
        access
            .send_message_and_wait(self.handle.scope(), message, options)
            .await
    }

    pub async fn send_user_message(
        &self,
        content: CustomMessageContent,
        options: SendUserMessageOptions,
    ) -> PluginContextResult<()> {
        let access = self.handle.access()?;
        access
            .send_user_message_and_wait(self.handle.scope(), content, options)
            .await
    }
}

#[derive(Clone)]
pub enum SessionReplacement {
    Cancelled,
    Replaced(ReplacedSessionContext),
}
