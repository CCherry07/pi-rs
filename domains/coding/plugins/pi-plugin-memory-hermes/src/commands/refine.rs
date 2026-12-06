//! `/refine [focus]` manual self-improvement review command.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use pi_plugin::{
    Command, CommandContext, CommandError, CommandOutcome, CommandSpec, ContextParts, NoticeLevel,
    RegisterContext,
};

use super::notify;
use crate::config::HermesMemoryConfig;
use crate::review::{ReviewScheduler, execution::HermesRuns, transport};

pub(super) fn register(
    context: &mut RegisterContext<'_>,
    runs: Arc<HermesRuns>,
    config: HermesMemoryConfig,
    review: Arc<ReviewScheduler>,
) -> pi_plugin::Result<()> {
    context.register_command(Arc::new(RefineCommand {
        runs,
        config,
        review,
    }))
}

struct RefineCommand {
    runs: Arc<HermesRuns>,
    config: HermesMemoryConfig,
    review: Arc<ReviewScheduler>,
}

#[async_trait]
impl Command for RefineCommand {
    fn spec(&self) -> CommandSpec {
        CommandSpec {
            name: "refine".to_string(),
            description: "Run the memory and skill self-improvement review now".to_string(),
            argument_hint: Some("[focus]".to_string()),
        }
    }

    async fn execute(
        &self,
        context: CommandContext,
        arguments: String,
    ) -> Result<CommandOutcome, CommandError> {
        context
            .signal()
            .check()
            .map_err(|_| CommandError::Aborted)?;
        let arguments = arguments.trim();
        let snapshot = context.session.snapshot()?;
        if !snapshot
            .branch()
            .iter()
            .any(|entry| entry.kind() == &pi_plugin::SessionEntryKind::Message)
        {
            notify(
                &context,
                "Nothing to refine yet — the conversation is empty.",
            )?;
            return Ok(CommandOutcome::Handled);
        }
        let session_id = context.session.id()?;
        let Some((signal, completion)) = self.review.begin_review(session_id) else {
            notify(&context, "A self-improvement review is already running.")?;
            return Ok(CommandOutcome::Handled);
        };
        let review_skills = context
            .session
            .active_tools()?
            .iter()
            .any(|tool| tool == "skill_manage");
        let focus = (!arguments.is_empty()).then_some(arguments);
        let prompt = transport::review_prompt_with_focus(true, review_skills, focus);
        let suffix = focus.map_or_else(String::new, |focus| format!(" (focus: {focus})"));
        notify(
            &context,
            format!(
                "⚗ Reviewing this conversation in the background{suffix} — any memory/skill updates will be reported when done."
            ),
        )?;
        let parts = ContextParts::new(context.plugin_context_handle());
        let config = self.config.clone();
        let runs = Arc::clone(&self.runs);
        tokio::spawn(async move {
            let _completion = completion;
            match transport::run_review(
                &parts.session,
                &parts.models,
                &config,
                runs,
                &prompt,
                signal,
                Duration::from_secs(120),
            )
            .await
            {
                Ok(outcome) => {
                    for error in
                        transport::finish_review(&parts.session, &parts.ui, &config, &outcome)
                    {
                        let _ = parts
                            .ui
                            .notify(NoticeLevel::Error, format!("/refine: {error}"));
                    }
                }
                Err(error) => {
                    let _ = parts
                        .ui
                        .notify(NoticeLevel::Error, format!("/refine failed: {error}"));
                }
            }
        });
        Ok(CommandOutcome::Handled)
    }
}
