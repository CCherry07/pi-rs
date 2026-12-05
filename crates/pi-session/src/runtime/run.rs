use super::activity::{ActivityPhase, CancellationStage};
use super::options::AutoRetrySettings;
use super::{
    AgentSession, PreparedSessionPrompt, PromptDisposition, PromptOutcome, SessionInput,
    SessionSubmission,
};
use crate::{MAIN_LANE, QueueKind, QueueSnapshot, SessionError};
use pi_agent::{AgentLoopOutcome, AgentLoopStop};
use pi_core::{AbortHandle, Message, StopReason};
use pi_plugin::{CommandOutcome, InputStreamingBehavior};
use pi_runtime::PreparedTextSubmission;
use pi_telemetry::{
    OperationStartAttributes, RunEnd, RunOperationKind, RunOutcome as TelemetryRunOutcome, RunSpan,
    RunStart, SpanStatus,
};

impl AgentSession {
    /// Invokes an exact registered command from a product control.
    ///
    /// Unknown names are errors, never model input. The existing submission
    /// pipeline executes handled commands immediately even during an active
    /// run; transformed input passes through input hooks and the normal queue
    /// exactly once. This does not manufacture a tool call or result.
    pub async fn invoke_command(
        &self,
        name: &str,
        arguments: &str,
    ) -> Result<PromptOutcome, SessionError> {
        self.ensure_open()?;
        if name.is_empty()
            || name
                .chars()
                .any(|character| character.is_whitespace() || character == '/')
            || !self
                .runtime
                .command_specs()
                .iter()
                .any(|command| command.name == name)
        {
            return Err(SessionError::Runtime(format!(
                "registered command is unavailable: {name}"
            )));
        }
        self.prompt(if arguments.is_empty() {
            format!("/{name}")
        } else {
            format!("/{name} {arguments}")
        })
        .await
    }

    /// Processes user text and images through commands and input hooks.
    ///
    /// Handled input returns without starting a run. During an active durable
    /// run, unhandled input is queued as steering; otherwise this waits through
    /// the complete run and its settled callbacks.
    pub async fn prompt(
        &self,
        input: impl Into<SessionInput>,
    ) -> Result<PromptOutcome, SessionError> {
        self.prompt_with_receipt(input, |_| {}).await
    }

    /// Reports successful input preparation exactly once. A started receipt is
    /// sent after admission commits and before provider execution; errors before
    /// that point return without a receipt. The future still owns full settlement.
    pub async fn prompt_with_receipt(
        &self,
        input: impl Into<SessionInput>,
        receipt: impl FnOnce(PromptDisposition) + Send,
    ) -> Result<PromptOutcome, SessionError> {
        self.prompt_with_streaming_behavior_and_receipt(
            input,
            Some(InputStreamingBehavior::Steer),
            receipt,
        )
        .await
    }

    /// Processes commands and input hooks before applying the caller's concurrent-input policy.
    /// `None` rejects ordinary input while a run is active, after interception hooks.
    pub async fn prompt_with_streaming_behavior_and_receipt(
        &self,
        input: impl Into<SessionInput>,
        streaming_behavior: Option<InputStreamingBehavior>,
        receipt: impl FnOnce(PromptDisposition) + Send,
    ) -> Result<PromptOutcome, SessionError> {
        let Some(submission) = self.prepare_text_command(input.into()).await? else {
            receipt(PromptDisposition::Handled);
            return Ok(PromptOutcome::Handled);
        };
        if self.activity.is_summarizing() {
            return Err(SessionError::Runtime("Cannot submit a prompt while compaction is in progress. Wait for compaction to finish and retry.".into()));
        }
        if self.accepts_live_messages() {
            let SessionSubmission::Text {
                display_text,
                input,
            } = submission
            else {
                unreachable!("text command preparation only produces text submissions");
            };
            let expected = self.activity.delivery_target()?;
            let prepared = self
                .runtime
                .process_queued_input_after_command(
                    display_text,
                    input.text,
                    input.images,
                    input.source,
                    streaming_behavior,
                )
                .await?;
            let outcome = if matches!(prepared, pi_runtime::QueuedTextOutcome::Handled) {
                PromptOutcome::Handled
            } else {
                let kind = match streaming_behavior {
                    Some(InputStreamingBehavior::Steer) => QueueKind::Steer,
                    Some(InputStreamingBehavior::FollowUp) => QueueKind::FollowUp,
                    None => return Err(SessionError::Runtime("Agent is already processing. Specify streamingBehavior ('steer' or 'followUp') to queue the message.".into())),
                };
                self.activity
                    .enqueue_text(self.runtime.agent(), Some(expected), kind, prepared)?
            };
            receipt(outcome.disposition());
            return Ok(outcome);
        }
        let mut receipt = Some(receipt);
        let result = self
            .run_submission_with_receipt(submission, || {
                if let Some(receipt) = receipt.take() {
                    receipt(PromptDisposition::Started);
                }
            })
            .await?;
        if let Some(receipt) = receipt {
            receipt(PromptDisposition::Handled);
        }
        Ok(match result {
            Some(outcome) => PromptOutcome::Agent(outcome),
            None => PromptOutcome::Handled,
        })
    }

    /// Commands may switch the current session, so they run before activity
    /// admission. Input hooks remain inside the admitted generation lease.
    pub(super) async fn prepare_text_command(
        &self,
        mut input: SessionInput,
    ) -> Result<Option<SessionSubmission>, SessionError> {
        self.ensure_open()?;
        let display_text = input.text.clone();
        let command = if self.accepts_live_messages() {
            self.runtime
                .execute_live_extension_command(&input.text)
                .await?
        } else {
            self.runtime.execute_extension_command(&input.text).await?
        };
        if let Some(outcome) = command {
            match outcome {
                CommandOutcome::Handled => return Ok(None),
                CommandOutcome::TransformInput(transformed) => input.text = transformed,
            }
        }
        Ok(Some(SessionSubmission::Text {
            display_text,
            input,
        }))
    }

    pub(super) async fn run_submission(
        &self,
        submission: SessionSubmission,
    ) -> Result<Option<AgentLoopOutcome>, SessionError> {
        self.run_submission_with_receipt(submission, || {}).await
    }

    async fn run_submission_with_receipt(
        &self,
        submission: SessionSubmission,
        admitted: impl FnOnce() + Send,
    ) -> Result<Option<AgentLoopOutcome>, SessionError> {
        self.run_submission_at_epoch(submission, admitted, self.submission_abort_epoch())
            .await
    }

    async fn run_submission_at_epoch(
        &self,
        submission: SessionSubmission,
        admitted: impl FnOnce() + Send,
        abort_epoch: u64,
    ) -> Result<Option<AgentLoopOutcome>, SessionError> {
        let _operation = loop {
            self.check_submission_epoch(abort_epoch)?;
            if let Some(current) = self.refreshed_generation().await? {
                return Box::pin(current.run_submission_at_epoch(
                    submission,
                    admitted,
                    abort_epoch,
                ))
                .await;
            }
            let operation = self.activity.begin(ActivityPhase::Preparing).await;
            self.check_submission_epoch(abort_epoch)?;
            if let Some(current) = self.replacement_generation() {
                drop(operation);
                return Box::pin(current.run_submission_at_epoch(
                    submission,
                    admitted,
                    abort_epoch,
                ))
                .await;
            }
            // A previous activity or another submitter may have won admission
            // while we waited. Recheck at the actual boundary; never hold the
            // activity gate while asking the manager to replace this generation.
            if self.generation_is_stale()? {
                drop(operation);
                continue;
            }
            self.ensure_open()?;
            break operation;
        };
        let (prepared, run_id) = match submission {
            SessionSubmission::Text {
                display_text,
                input,
            } => {
                let prepared = match self
                    .runtime
                    .prepare_submission_after_command_with_source(
                        display_text,
                        input.text,
                        input.images,
                        input.source,
                    )
                    .await?
                {
                    PreparedTextSubmission::Handled => return Ok(None),
                    PreparedTextSubmission::Agent(prepared) => prepared,
                };
                if self.activity.is_aborted() {
                    return Err(SessionError::Cancelled("session input"));
                }
                // Pi runs input interception/expansion before pre-prompt checks.
                // A handled input must not summarize or edit the previous turn.
                self.compact_before_prompt().await?;
                if self.activity.is_aborted() {
                    return Ok(None);
                }
                let run_id = self.activity.begin_text(
                    prepared.generation(),
                    prepared.display_text(),
                    prepared.text(),
                    prepared.user_message(),
                )?;
                (PreparedSessionPrompt::Text(prepared), run_id)
            }
            SessionSubmission::Messages(messages) => {
                self.compact_before_prompt().await?;
                if self.activity.is_aborted() {
                    return Ok(None);
                }
                let prepared = self.runtime.prepare_message_submission(messages).await;
                if self.activity.is_aborted() {
                    return Err(SessionError::Cancelled("session input"));
                }
                let run_id = self
                    .activity
                    .begin_messages(prepared.generation(), prepared.messages())?;
                (PreparedSessionPrompt::Messages(prepared), run_id)
            }
            SessionSubmission::Queued => {
                self.compact_before_prompt().await?;
                if self.activity.is_aborted() {
                    return Ok(None);
                }
                let Some((entry_id, message)) = self.activity.next_queued() else {
                    return Ok(None);
                };
                let prepared = self.runtime.prepare_message_submission(vec![message]).await;
                if self.activity.is_aborted() {
                    return Err(SessionError::Cancelled("queued input"));
                }
                let run_id = self
                    .activity
                    .begin_queued(prepared.generation(), &entry_id)?;
                (PreparedSessionPrompt::Messages(prepared), run_id)
            }
        };
        self.activity.activate_idle_queue(self.runtime.agent())?;
        admitted();
        let telemetry = self.runtime.agent().telemetry_context();
        let run_span = telemetry.start_span::<RunSpan>(RunStart {
            operation: OperationStartAttributes {
                session_id: self
                    .runtime
                    .agent()
                    .session_id()
                    .unwrap_or_else(|| "unsaved".to_string()),
                lane_name: MAIN_LANE.to_string(),
                operation_id: run_id.clone(),
                recovery: false,
            },
            kind: RunOperationKind::Run,
        });
        let recorded = match prepared {
            PreparedSessionPrompt::Text(prepared) => prepared.run().await,
            PreparedSessionPrompt::Messages(prepared) => prepared.run().await,
        };
        let mut result = match recorded {
            Ok(outcome) => self.finish_prompt_locked(outcome).await,
            Err(error) => Err(SessionError::from(error)),
        };
        if let Err(original) = &result
            && let Err(recovery) = self.restore_discovery_selection_after_failure()
        {
            result = Err(SessionError::Runtime(format!(
                "{original}; restoring the saved tool selection failed: {recovery}"
            )));
        }
        if let Err(error) = self.context_updates.reconcile()
            && result.is_ok()
        {
            result = Err(error);
        }
        let finish_result = self
            .activity
            .finish_run(self.runtime.agent(), &run_id, &result);
        self.emit_agent_settled().await;
        let (telemetry_outcome, telemetry_error) = match (&result, &finish_result) {
            (Ok(outcome), Ok(())) if outcome.stop == AgentLoopStop::Aborted => {
                (TelemetryRunOutcome::Aborted, None)
            }
            (Ok(_), Ok(())) => (TelemetryRunOutcome::Completed, None),
            (Err(_), _) | (Ok(_), Err(_)) => (
                TelemetryRunOutcome::Failed,
                Some(("session_run_failed".to_string(), "session".to_string())),
            ),
        };
        run_span.set_end_attributes(RunEnd {
            outcome: Some(telemetry_outcome),
            error_code: telemetry_error.as_ref().map(|(code, _)| code.clone()),
            error_type: telemetry_error.map(|(_, message)| message),
        });
        if telemetry_outcome == TelemetryRunOutcome::Failed {
            run_span.set_status(SpanStatus::Error);
        }
        run_span.finish();
        match (result, finish_result) {
            (Ok(outcome), Ok(())) => Ok(Some(outcome)),
            (Err(error), _) => Err(error),
            (Ok(_), Err(error)) => Err(error),
        }
    }

    /// Message listeners acknowledge persistence after Agent state reduction.
    /// A failed result write must not leave its discovered selection active;
    /// a batch that did commit remains authoritative even if a later listener
    /// failed. This is an in-memory repair and appends no history entry.
    fn restore_discovery_selection_after_failure(&self) -> Result<(), SessionError> {
        if let Some(selected) = self.store.selected_active_tools()? {
            let effective = self.activity.tool_selection.without_unavailable(selected);
            if effective != self.runtime.active_tools() {
                self.runtime.set_active_tools(effective)?;
            }
        }
        Ok(())
    }

    /// Queues a steering message for the active run after command/input-hook
    /// preprocessing. The durable queue record is committed before the Agent
    /// can observe the message.
    pub async fn steer(
        &self,
        input: impl Into<SessionInput>,
    ) -> Result<PromptOutcome, SessionError> {
        self.queue_input(input.into(), QueueKind::Steer).await
    }

    /// Queues a follow-up message for the active run.
    pub async fn follow_up(
        &self,
        input: impl Into<SessionInput>,
    ) -> Result<PromptOutcome, SessionError> {
        self.queue_input(input.into(), QueueKind::FollowUp).await
    }

    /// Queues explicit user input, including while idle, without executing extension commands.
    pub async fn queue_user_input(
        &self,
        input: impl Into<SessionInput>,
        behavior: InputStreamingBehavior,
    ) -> Result<PromptOutcome, SessionError> {
        self.ensure_open()?;
        let input = input.into();
        if let Some(name) = input
            .text
            .strip_prefix('/')
            .and_then(|text| text.split_whitespace().next())
            && self.runtime.command_catalog().iter().any(|entry| {
                entry.spec.name == name
                    && entry.metadata.source == pi_plugin::CommandSource::Extension
            })
        {
            return Err(SessionError::Runtime(format!(
                "Extension command \"/{name}\" cannot be queued. Use prompt() or execute the command when not streaming."
            )));
        }
        let expected = if self.accepts_live_messages() {
            Some(self.activity.delivery_target()?)
        } else {
            None
        };
        let streaming_behavior = expected.as_ref().map(|_| behavior);
        let mut prepared = self
            .runtime
            .process_queued_input_after_command(
                input.text.clone(),
                input.text,
                input.images,
                input.source,
                streaming_behavior,
            )
            .await?;
        if let pi_runtime::QueuedTextOutcome::Message {
            display_text, text, ..
        } = &mut prepared
        {
            *display_text = text.clone();
        }
        let kind = match behavior {
            InputStreamingBehavior::Steer => QueueKind::Steer,
            InputStreamingBehavior::FollowUp => QueueKind::FollowUp,
        };
        self.activity
            .enqueue_text(self.runtime.agent(), expected, kind, prepared)
    }

    /// Enqueues an extension-created user or custom message without running
    /// text preprocessing. The durable queue record is committed before the
    /// live agent can observe steer/follow-up delivery.
    pub fn enqueue_message(
        &self,
        message: Message,
        kind: QueueKind,
    ) -> Result<PromptOutcome, SessionError> {
        self.ensure_open()?;
        self.activity
            .enqueue_message(self.runtime.agent(), message, kind)
    }

    /// Clears durable and live queues together and returns their editor-ready text.
    pub fn clear_queue(&self) -> Result<QueueSnapshot, SessionError> {
        self.ensure_open()?;
        self.activity.clear_queue(self.runtime.agent())
    }

    /// Store preprocessed input for the next explicitly requested run, without
    /// injecting it into the current agent loop or starting provider work.
    pub async fn queue_next_run(
        &self,
        input: impl Into<SessionInput>,
    ) -> Result<PromptOutcome, SessionError> {
        self.ensure_open()?;
        let input = input.into();
        let prepared = self
            .runtime
            .process_queued_input_with_source(
                input.text,
                input.images,
                input.source,
                Some(InputStreamingBehavior::FollowUp),
            )
            .await?;
        self.ensure_open()?;
        self.activity
            .enqueue_text(self.runtime.agent(), None, QueueKind::NextRun, prepared)
    }

    /// Explicitly run one durable next-run item. Opening/resuming never calls this.
    pub async fn run_next_queued(&self) -> Result<PromptOutcome, SessionError> {
        Ok(
            match self.run_submission(SessionSubmission::Queued).await? {
                Some(outcome) => PromptOutcome::Agent(outcome),
                None => PromptOutcome::Handled,
            },
        )
    }

    pub fn cancel_queued(&self, entry_id: &str) -> Result<(), SessionError> {
        self.ensure_open()?;
        self.activity
            .edit_queue(self.runtime.agent(), entry_id, None)
    }

    /// Move inside one delivery queue; `None` means its end. Old IDs are rejected
    /// when an agent has consumed input or another editor has already moved it.
    pub fn move_queued(&self, entry_id: &str, before: Option<&str>) -> Result<(), SessionError> {
        self.ensure_open()?;
        self.activity
            .edit_queue(self.runtime.agent(), entry_id, Some(before))
    }

    /// Requests cancellation without waiting for the operation gate. Any
    /// undelivered queue items are retained for [`Self::clear_queue`].
    pub fn abort(&self) {
        if let Some(epoch) = self.submission_abort_epoch.get() {
            epoch.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        }
        self.activity.abort();
        self.runtime.abort();
    }

    /// Cancels the current activity and waits for its settlement callbacks to finish.
    pub async fn abort_and_wait(&self) {
        self.abort();
        self.wait_for_idle().await;
    }

    pub fn abort_retry(&self) {
        self.activity.abort_stage(CancellationStage::Retry);
    }

    pub(super) async fn queue_input(
        &self,
        input: SessionInput,
        kind: QueueKind,
    ) -> Result<PromptOutcome, SessionError> {
        self.ensure_open()?;
        let expected = self.activity.delivery_target()?;
        let behavior = match kind {
            QueueKind::Steer => InputStreamingBehavior::Steer,
            QueueKind::FollowUp => InputStreamingBehavior::FollowUp,
            QueueKind::NextRun => {
                return Err(SessionError::InvalidEntry(
                    "next-run queue cannot target an active run".to_string(),
                ));
            }
        };
        let prepared = self
            .runtime
            .process_queued_input_with_source(
                input.text,
                input.images,
                input.source,
                Some(behavior),
            )
            .await?;
        self.activity
            .enqueue_text(self.runtime.agent(), Some(expected), kind, prepared)
    }

    /// Runs a protocol-neutral, already-structured message batch.
    ///
    /// External adapters use this when their prompt vocabulary contains roles
    /// or content blocks beyond [`SessionInput`]'s text-and-image interface.
    /// It skips text commands/input hooks and waits for activity admission and
    /// full settlement, rather than queuing input into an existing run.
    pub async fn run_messages(
        &self,
        messages: Vec<Message>,
    ) -> Result<AgentLoopOutcome, SessionError> {
        self.run_messages_with_receipt(messages, || {}).await
    }

    pub(crate) async fn run_messages_with_receipt(
        &self,
        messages: Vec<Message>,
        admitted: impl FnOnce() + Send,
    ) -> Result<AgentLoopOutcome, SessionError> {
        Ok(self
            .run_submission_with_receipt(SessionSubmission::Messages(messages), admitted)
            .await?
            .expect("structured input cannot be handled by text preprocessing"))
    }

    pub(super) async fn emit_agent_settled(&self) {
        let aborted = self.activity.is_aborted();
        self.runtime.dispatch_agent_settled(aborted).await;
        self.events
            .publish_agent_settled(self.runtime.agent().state(), aborted);
    }

    pub(super) async fn finish_prompt_locked(
        &self,
        outcome: AgentLoopOutcome,
    ) -> Result<AgentLoopOutcome, SessionError> {
        self.activity.set_retry_attempt(0);
        let mut outcome = outcome;
        let mut retry_attempt = 0_u32;
        let mut continued_messages = Vec::new();
        loop {
            self.context_updates.reconcile()?;
            outcome.final_context.messages = self.runtime.agent().state().messages.as_ref().clone();
            let overflow = if !self.activity.is_aborted()
                && !matches!(
                    outcome.stop,
                    AgentLoopStop::Aborted | AgentLoopStop::TerminatedByTools
                )
                && let Some(message) = last_assistant(&outcome)
            {
                self.maybe_overflow_compact_locked(message).await?
            } else {
                None
            };
            if let Some(retry) = overflow {
                if retry_attempt > 0 {
                    self.events.publish_auto_retry_end(
                        false,
                        retry_attempt,
                        assistant_error_message(&outcome).map(ToOwned::to_owned),
                    );
                    retry_attempt = 0;
                    self.activity.set_retry_attempt(0);
                }
                if retry {
                    continued_messages.append(&mut outcome.new_messages);
                    outcome = self.runtime.continue_activity().await?;
                    continue;
                }
            }

            let retry_settings = self.retry_settings();
            if overflow.is_none()
                && !self.activity.is_aborted()
                && retry_settings.enabled
                && retry_attempt < retry_settings.max_retries
                && is_retryable_assistant_outcome(&outcome)
            {
                retry_attempt = retry_attempt.saturating_add(1);
                self.activity.set_retry_attempt(retry_attempt);
                let delay_ms = retry_delay_ms(retry_settings.base_delay_ms, retry_attempt);
                self.events.publish_auto_retry_start(
                    retry_attempt,
                    retry_settings.max_retries,
                    delay_ms,
                    assistant_error_message(&outcome)
                        .unwrap_or("Unknown error")
                        .to_string(),
                );
                if let Some(assistant) = last_assistant(&outcome) {
                    self.context_updates.omit_failed_assistant(assistant)?;
                }
                if !self.wait_for_retry_delay(delay_ms).await {
                    self.events.publish_auto_retry_end(
                        false,
                        retry_attempt,
                        Some("Retry cancelled".to_string()),
                    );
                    continued_messages.append(&mut outcome.new_messages);
                    outcome.new_messages = continued_messages;
                    // Cancellation stops the scheduled retry; the last provider attempt keeps
                    // its error outcome because no aborted response was started.
                    return Ok(outcome);
                }
                match self.runtime.continue_activity().await {
                    Ok(retried) => {
                        continued_messages.append(&mut outcome.new_messages);
                        outcome = retried;
                        continue;
                    }
                    Err(error) => {
                        self.events.publish_auto_retry_end(
                            false,
                            retry_attempt,
                            Some(error.to_string()),
                        );
                        return Err(error.into());
                    }
                }
            }

            if retry_attempt > 0 {
                self.events.publish_auto_retry_end(
                    assistant_outcome_succeeded(&outcome),
                    retry_attempt,
                    assistant_error_message(&outcome).map(ToOwned::to_owned),
                );
                retry_attempt = 0;
                self.activity.set_retry_attempt(0);
            }
            if overflow.is_none()
                && !matches!(
                    outcome.stop,
                    AgentLoopStop::Aborted | AgentLoopStop::TerminatedByTools
                )
            {
                self.maybe_threshold_compact_locked(false).await?;
            }
            if !self.activity.is_aborted() && outcome.stop != AgentLoopStop::Aborted {
                if !self.activity.is_stopped() && self.runtime.agent().has_queued_messages() {
                    continued_messages.append(&mut outcome.new_messages);
                    outcome = self.runtime.continue_activity().await?;
                    continue;
                }
                let (abort, signal) = AbortHandle::new();
                self.activity
                    .register_cancellation(CancellationStage::Boundary, abort);
                let activity = match outcome.stop {
                    AgentLoopStop::ProviderError | AgentLoopStop::MaxToolIterations => {
                        pi_plugin::AgentActivityOutcome::Error
                    }
                    _ => pi_plugin::AgentActivityOutcome::Completed,
                };
                let run_id = pi_core::RunId::new(
                    self.activity
                        .run_id()
                        .unwrap_or_else(|| self.store.id().to_owned()),
                );
                let continuation = {
                    let _phase = self.activity.phase(ActivityPhase::BeforeSettle);
                    self.run_boundary(&run_id, None, activity, &signal).await
                };
                self.activity
                    .clear_cancellation(CancellationStage::Boundary);
                if continuation? && !self.activity.is_aborted() && !self.activity.is_stopped() {
                    self.context_updates.reconcile()?;
                    continued_messages.append(&mut outcome.new_messages);
                    outcome = self.runtime.continue_activity().await?;
                    continue;
                }
            }
            self.context_updates.reconcile()?;
            outcome.final_context.messages = self.runtime.agent().state().messages.as_ref().clone();
            if self.activity.is_aborted() {
                outcome.stop = AgentLoopStop::Aborted;
            }
            continued_messages.append(&mut outcome.new_messages);
            outcome.new_messages = continued_messages;
            return Ok(outcome);
        }
    }

    pub(super) async fn wait_for_retry_delay(&self, delay_ms: u64) -> bool {
        let _phase = self.activity.phase(ActivityPhase::RetryWait);
        let (abort, signal) = AbortHandle::new();
        self.activity
            .register_cancellation(CancellationStage::Retry, abort);
        let cancelled = tokio::select! {
            () = tokio::time::sleep(std::time::Duration::from_millis(delay_ms)) => false,
            () = signal.wait() => true,
        };
        self.activity.clear_cancellation(CancellationStage::Retry);
        !cancelled
    }
}

pub(super) fn last_assistant(outcome: &AgentLoopOutcome) -> Option<&pi_core::AssistantMessage> {
    outcome
        .final_context
        .messages
        .iter()
        .rev()
        .find_map(|message| match message {
            Message::Assistant(message) => Some(message.as_ref()),
            _ => None,
        })
}

pub(super) fn assistant_error_message(outcome: &AgentLoopOutcome) -> Option<&str> {
    last_assistant(outcome)?.error_message.as_deref()
}

pub(super) fn assistant_outcome_succeeded(outcome: &AgentLoopOutcome) -> bool {
    last_assistant(outcome).is_some_and(|message| message.stop_reason != StopReason::Error)
}

pub(super) fn will_retry_after_agent_end(
    messages: &[Message],
    settings: AutoRetrySettings,
    attempt: u32,
) -> bool {
    if !settings.enabled || attempt >= settings.max_retries {
        return false;
    }
    messages.iter().rev().find_map(|message| match message {
        Message::Assistant(message) => Some(
            message.stop_reason == StopReason::Error
                && !super::compaction::is_context_overflow_error(message)
                && message
                    .error_message
                    .as_deref()
                    .is_some_and(pi_plugin::is_retryable_provider_error_message),
        ),
        _ => None,
    }) == Some(true)
}

pub(super) fn retry_delay_ms(base_delay_ms: u64, attempt: u32) -> u64 {
    let multiplier = 1_u64
        .checked_shl(attempt.saturating_sub(1))
        .unwrap_or(u64::MAX);
    base_delay_ms.saturating_mul(multiplier)
}

pub(super) fn is_retryable_assistant_outcome(outcome: &AgentLoopOutcome) -> bool {
    let Some(message) = last_assistant(outcome) else {
        return false;
    };
    if message.stop_reason != StopReason::Error
        || super::compaction::is_context_overflow_error(message)
    {
        return false;
    }
    let Some(error) = message.error_message.as_deref() else {
        return false;
    };
    pi_plugin::is_retryable_provider_error_message(error)
}
