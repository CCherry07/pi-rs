use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use pi_core::{
    CustomMessageContent, ToolCallId, ToolExecutionMode, ToolResult, ToolSpec, ToolUpdate,
};
use pi_plugin::{IsolatedSessionRequest, Tool, ToolContext, ToolError, ToolUpdateSink};
use serde::Deserialize;
use serde_json::{Value, json, value::RawValue};

use crate::catalog::SubagentCatalog;
use crate::launch_context::{ForkTurns, LaunchContext};
use crate::launch_plan::SubagentLaunchPlan;
use crate::runtime::{
    AgentSnapshot, SubagentRuntime, WaitEvaluation, WaitMode, result_with_details,
};
use crate::{parse_json, raw_json};

#[derive(Clone, Copy)]
pub(crate) enum AgentToolKind {
    Spawn,
    SendMessage,
    FollowUp,
    Wait,
    Interrupt,
    List,
}

pub(crate) struct AgentTool {
    runtime: SubagentRuntime,
    catalog: SubagentCatalog,
    max_depth: usize,
    kind: AgentToolKind,
}

impl AgentTool {
    pub(crate) fn new(
        runtime: SubagentRuntime,
        catalog: SubagentCatalog,
        max_depth: usize,
        kind: AgentToolKind,
    ) -> Self {
        Self {
            runtime,
            catalog,
            max_depth,
            kind,
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SpawnInput {
    agent: String,
    task: String,
    #[serde(rename = "fork_turns")]
    fork_turns: Option<ForkTurns>,
    #[serde(default)]
    detached: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SendMessageInput {
    target: String,
    message: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FollowUpInput {
    target: String,
    task: String,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct WaitInput {
    targets: Vec<String>,
    #[serde(default)]
    mode: WaitInputMode,
    timeout_ms: Option<u64>,
}

#[derive(Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
enum WaitInputMode {
    #[default]
    Any,
    All,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TargetInput {
    target: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EmptyInput {}

#[async_trait]
impl Tool for AgentTool {
    fn spec(&self) -> ToolSpec {
        let profiles = self.catalog.profile_names();
        let (name, label, description, properties, required, guidelines) = match self.kind {
            AgentToolKind::Spawn => (
                "spawn_agent",
                "Spawn agent",
                "Submit one configured child agent asynchronously. Capacity is allocated per root and excess work queues FIFO. The returned agent id names a reusable child session; reports join the parent context by default, wait_agent provides explicit barriers, and followup_task starts later turns.",
                json!({
                    "agent":{"type":"string","enum":profiles},
                    "task":{"type":"string","minLength":1},
                    "fork_turns":{"type":"string","pattern":"^(none|all|[1-9][0-9]*)$","description":"Context to inherit: none, all, or a positive number of recent turns. Omission uses the agent profile default."},
                    "detached":{"type":"boolean","default":false,"description":"Opt out of automatically joining the bounded task report into the parent context."}
                }),
                vec!["agent", "task"],
                vec!["Use multiple spawn_agent calls in the same assistant response for independent parallel work. Spawn returns before the child finishes; set detached only when its report should not automatically rejoin the parent context.".to_string()],
            ),
            AgentToolKind::SendMessage => (
                "send_message",
                "Message agent",
                "Send information without starting a new child turn. Use an exact direct-child agent id, or target parent from inside an assigned child.",
                json!({
                    "target":{"type":"string","minLength":1},
                    "message":{"type":"string","minLength":1}
                }),
                vec!["target", "message"],
                vec![],
            ),
            AgentToolKind::FollowUp => (
                "followup_task",
                "Follow up agent",
                "Give an existing direct child more work. An idle child starts a new turn in the same session; a running child receives a durable follow-up in its current turn.",
                json!({
                    "target":{"type":"string","minLength":1},
                    "task":{"type":"string","minLength":1}
                }),
                vec!["target", "task"],
                vec![],
            ),
            AgentToolKind::Wait => (
                "wait_agent",
                "Wait for agents",
                "Wait until any or all exact direct-child agent ids settle or send a message. Assigned children may wait on parent for a parent message. A timeout returns a normal running snapshot and never interrupts work.",
                json!({
                    "targets":{"type":"array","minItems":1,"maxItems":8,"uniqueItems":true,"items":{"type":"string","minLength":1,"description":"Exact direct-child agent id, or parent inside an assigned child."}},
                    "mode":{"type":"string","enum":["any","all"],"default":"any"},
                    "timeoutMs":{"type":"integer","minimum":0,"maximum":3600000,"default":120000}
                }),
                vec!["targets"],
                vec!["mode:any is the collaboration equivalent of Promise.race. Re-evaluate the plan after each returned result or message.".to_string()],
            ),
            AgentToolKind::Interrupt => (
                "interrupt_agent",
                "Interrupt agent",
                "Request cancellation of one direct child's active turn while preserving the child session for future follow-ups.",
                json!({"target":{"type":"string","minLength":1}}),
                vec!["target"],
                vec![],
            ),
            AgentToolKind::List => (
                "list_agents",
                "List agents",
                "Return a read-only snapshot of the caller's descendant agent tree.",
                json!({}),
                vec![],
                vec![],
            ),
        };
        ToolSpec {
            output_schema: None,
            constrained_sampling: None,
            name: name.to_string(),
            label: label.to_string(),
            description: description.to_string(),
            parameters: raw_json(&json!({
                "type":"object",
                "properties":properties,
                "required":required,
                "additionalProperties":false
            })),
            execution_mode: ToolExecutionMode::Parallel,
            prompt_snippet: None,
            prompt_guidelines: guidelines,
        }
    }

    fn validate_arguments(&self, input: &Arc<RawValue>) -> Result<(), ToolError> {
        let input: Value =
            parse_json(input).map_err(|error| ToolError::InvalidArguments(error.to_string()))?;
        match self.kind {
            AgentToolKind::Spawn => parse::<SpawnInput>(input.clone()).map(|_| ()),
            AgentToolKind::SendMessage => parse::<SendMessageInput>(input.clone()).map(|_| ()),
            AgentToolKind::FollowUp => parse::<FollowUpInput>(input.clone()).map(|_| ()),
            AgentToolKind::Wait => {
                parse::<WaitInput>(input.clone()).and_then(|input| validate_wait(&input))
            }
            AgentToolKind::Interrupt => parse::<TargetInput>(input.clone()).map(|_| ()),
            AgentToolKind::List => parse::<EmptyInput>(input.clone()).map(|_| ()),
        }
    }

    async fn execute(
        &self,
        context: ToolContext,
        _tool_call_id: ToolCallId,
        input: Arc<RawValue>,
        updates: ToolUpdateSink,
    ) -> Result<ToolResult, ToolError> {
        context.signal().check().map_err(|_| ToolError::Aborted)?;
        let input: Value =
            parse_json(&input).map_err(|error| ToolError::InvalidArguments(error.to_string()))?;
        match self.kind {
            AgentToolKind::Spawn => self.spawn(context, parse(input)?, updates).await,
            AgentToolKind::SendMessage => self.send(context, parse(input)?),
            AgentToolKind::FollowUp => self.follow_up(context, parse(input)?).await,
            AgentToolKind::Wait => self.wait(context, parse(input)?).await,
            AgentToolKind::Interrupt => self.interrupt(context, parse(input)?),
            AgentToolKind::List => self.list(context, parse(input)?),
        }
    }
}

impl AgentTool {
    async fn spawn(
        &self,
        context: ToolContext,
        input: SpawnInput,
        updates: ToolUpdateSink,
    ) -> Result<ToolResult, ToolError> {
        let agent_name = non_empty(&input.agent, "agent")?;
        let task = non_empty(&input.task, "task")?;
        let profile = self.catalog.profile(agent_name).ok_or_else(|| {
            ToolError::InvalidArguments(format!("unknown agent profile {agent_name:?}"))
        })?;
        let mut options = SubagentLaunchPlan::resolve(&profile, &context)?.into_options();
        LaunchContext::new(&context).apply(&mut options, input.fork_turns)?;
        let owner = context.session.id()?;
        self.runtime
            .bind_session(owner.clone(), context.session.clone());
        let ticket = self
            .runtime
            .begin_launch(&owner, profile.clone(), self.max_depth, input.detached)
            .map_err(|error| ToolError::Execution(error.to_string()))?;
        let mut guard = SpawnGuard {
            runtime: self.runtime.clone(),
            id: ticket.id().to_string(),
            committed: false,
        };
        self.runtime
            .set_task(ticket.id(), task)
            .map_err(|error| ToolError::Execution(error.to_string()))?;
        let request =
            IsolatedSessionRequest::new(CustomMessageContent::Text(ticket.child_prompt(task)))
                .options(options);
        if ticket.is_queued() {
            self.runtime
                .spawn_queued_launch(
                    owner,
                    ticket.id().to_string(),
                    context.session.clone(),
                    request,
                    profile.timeout,
                )
                .map_err(|error| ToolError::Execution(error.to_string()))?;
            guard.committed = true;
            let _ = updates.send(ToolUpdate {
                content: vec![pi_core::ContentBlock::Text(pi_core::TextContent::new(
                    format!("{} agent queued", profile.name),
                ))],
                details: Some(raw_json(&json!({
                    "agentId":ticket.id(),
                    "agent":profile.name,
                    "state":"queued"
                }))),
            });
            return Ok(result_with_details(
                format!(
                    "Agent {} queued asynchronously.\nAgent ID: {}\nState: queued\nwait_agent will observe it through launch and completion.",
                    profile.name,
                    ticket.id(),
                ),
                json!({
                    "agentId":ticket.id(),
                    "agent":profile.name,
                    "depth":ticket.depth(),
                    "state":ticket.state()
                }),
            ));
        }
        let handle = context.session.launch_isolated_session(request).await?;
        let turn = match self
            .runtime
            .attach_handle(&owner, ticket.id(), handle.clone())
        {
            Ok(turn) => turn,
            Err(error) => {
                let _ = handle.abort();
                return Err(ToolError::Execution(error.to_string()));
            }
        };
        let child_session_id = self
            .runtime
            .child_session_id(&owner, ticket.id())
            .map_err(|error| ToolError::Execution(error.to_string()))?;
        self.runtime.spawn_monitor(
            owner.clone(),
            ticket.id().to_string(),
            turn.clone(),
            profile.timeout,
        );
        guard.committed = true;
        let _ = updates.send(ToolUpdate {
            content: vec![pi_core::ContentBlock::Text(pi_core::TextContent::new(
                format!("{} agent started", profile.name),
            ))],
            details: Some(raw_json(&json!({
                "agentId":ticket.id(),
                "agent":profile.name,
                "state":"running",
                "turnId":turn.id().as_str(),
                "sessionId":child_session_id
            }))),
        });
        Ok(result_with_details(
            format!(
                "Agent {} started asynchronously.\nAgent ID: {}\nChild session ID: {}\nTurn ID: {}\nUse wait_agent with the exact id when you need its result.",
                profile.name,
                ticket.id(),
                child_session_id.as_deref().unwrap_or("not launched"),
                turn.id().as_str(),
            ),
            json!({
                "agentId":ticket.id(),
                "isolatedSessionId":handle.id().as_str(),
                "sessionId":child_session_id,
                "agent":profile.name,
                "depth":ticket.depth(),
                "state":"running",
                "turnId":turn.id().as_str()
            }),
        ))
    }

    fn send(&self, context: ToolContext, input: SendMessageInput) -> Result<ToolResult, ToolError> {
        let target = non_empty(&input.target, "target")?;
        let message = non_empty(&input.message, "message")?;
        let details = self
            .runtime
            .send_message(&context.session.id()?, target, message.to_string())
            .map_err(ToolError::Execution)?;
        Ok(result_with_details(message_receipt_text(&details), details))
    }

    async fn follow_up(
        &self,
        context: ToolContext,
        input: FollowUpInput,
    ) -> Result<ToolResult, ToolError> {
        let target = non_empty(&input.target, "target")?;
        let task = non_empty(&input.task, "task")?;
        let (started, turn_id) = self
            .runtime
            .follow_up(&context.session.id()?, target, task.to_string())
            .await
            .map_err(ToolError::Execution)?;
        Ok(result_with_details(
            if started {
                format!(
                    "Follow-up started a new turn in the existing agent session.\nAgent ID: {target}\nTurn ID: {turn_id}"
                )
            } else {
                format!(
                    "Follow-up joined the agent's active turn.\nAgent ID: {target}\nTurn ID: {turn_id}"
                )
            },
            json!({"agentId":target,"turnId":turn_id,"started":started}),
        ))
    }

    async fn wait(&self, context: ToolContext, input: WaitInput) -> Result<ToolResult, ToolError> {
        validate_wait(&input)?;
        let owner = context.session.id()?;
        self.runtime
            .validate_targets(&owner, &input.targets)
            .map_err(ToolError::Execution)?;
        let mode = match input.mode {
            WaitInputMode::Any => WaitMode::Any,
            WaitInputMode::All => WaitMode::All,
        };
        let timeout = Duration::from_millis(input.timeout_ms.unwrap_or(120_000));
        let (_registration, root) = self
            .runtime
            .register_wait(&owner)
            .map_err(ToolError::Execution)?;
        let mut runtime_changed = self.runtime.subscribe();
        let mut replacement = root.subscribe();
        let mut session_events = root.current().subscribe();
        let deadline = tokio::time::sleep(timeout);
        tokio::pin!(deadline);
        loop {
            match self
                .runtime
                .evaluate_wait(&owner, &input.targets, mode)
                .map_err(ToolError::Execution)?
            {
                WaitEvaluation::Ready { agents, messages } => {
                    let mut result_text = if messages.is_empty() {
                        "Agent wait condition satisfied.".to_string()
                    } else {
                        let messages = messages
                            .iter()
                            .map(|message| {
                                format!(
                                    "Message from {} (event {}):\n{}",
                                    message.from, message.id, message.message
                                )
                            })
                            .collect::<Vec<_>>()
                            .join("\n\n");
                        format!("Agent message requires attention.\n\n{messages}")
                    };
                    result_text.push_str("\n\n");
                    result_text.push_str(&model_visible_agent_summary(&agents));
                    return Ok(result_with_details(
                        result_text,
                        json!({"state":"ready","mode":match mode { WaitMode::Any => "any", WaitMode::All => "all" },"agents":agents,"messages":messages}),
                    ));
                }
                WaitEvaluation::Pending if timeout.is_zero() => {
                    let agents = self.runtime.list(&owner);
                    return Ok(result_with_details(
                        format!(
                            "Agent work is still running.\n\n{}",
                            model_visible_agent_summary(&agents)
                        ),
                        json!({"state":"running","timedOut":true,"agents":agents}),
                    ));
                }
                WaitEvaluation::Pending => {}
            }
            tokio::select! {
                biased;
                () = context.signal().wait() => return Err(ToolError::Aborted),
                () = &mut deadline => {
                    let agents = self.runtime.list(&owner);
                    return Ok(result_with_details(
                        format!(
                            "Wait window elapsed; agent work continues.\n\n{}",
                            model_visible_agent_summary(&agents)
                        ),
                        json!({"state":"running","timedOut":true,"agents":agents}),
                    ));
                }
                changed_result = runtime_changed.changed() => {
                    if changed_result.is_err() {
                        return Err(ToolError::Execution("agent runtime closed while waiting".into()));
                    }
                }
                replacement_result = replacement.changed() => {
                    if replacement_result.is_err() {
                        return Err(ToolError::Execution("root session closed while waiting".into()));
                    }
                    session_events = replacement.borrow_and_update().subscribe();
                }
                session_event = session_events.events.recv() => {
                    match session_event {
                        Ok(_) => {}
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            session_events = root.current().subscribe();
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                            return Err(ToolError::Execution("root session event stream closed while waiting".into()));
                        }
                    }
                }
            }
        }
    }

    fn interrupt(&self, context: ToolContext, input: TargetInput) -> Result<ToolResult, ToolError> {
        let target = non_empty(&input.target, "target")?;
        let snapshot = self
            .runtime
            .interrupt(&context.session.id()?, target)
            .map_err(ToolError::Execution)?;
        Ok(result_with_details(
            format!(
                "Interrupt request accepted; the agent session remains reusable.\n\n{}",
                model_visible_agent_summary(std::slice::from_ref(&snapshot))
            ),
            json!({"agent":snapshot}),
        ))
    }

    fn list(&self, context: ToolContext, _input: EmptyInput) -> Result<ToolResult, ToolError> {
        let agents = self.runtime.list(&context.session.id()?);
        let text = if agents.is_empty() {
            "No descendant agents.".to_string()
        } else {
            model_visible_agent_summary(&agents)
        };
        Ok(result_with_details(text, json!({"agents":agents})))
    }
}

struct SpawnGuard {
    runtime: SubagentRuntime,
    id: String,
    committed: bool,
}

impl Drop for SpawnGuard {
    fn drop(&mut self) {
        if !self.committed {
            self.runtime.cancel_launch(&self.id);
        }
    }
}

fn parse<T: serde::de::DeserializeOwned>(input: Value) -> Result<T, ToolError> {
    serde_json::from_value(input).map_err(|error| ToolError::InvalidArguments(error.to_string()))
}

fn non_empty<'a>(value: &'a str, field: &str) -> Result<&'a str, ToolError> {
    let value = value.trim();
    if value.is_empty() {
        Err(ToolError::InvalidArguments(format!(
            "{field} must not be empty"
        )))
    } else {
        Ok(value)
    }
}

fn message_receipt_text(details: &Value) -> String {
    let target = details
        .get("target")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let delivery = details
        .get("acceptedAs")
        .and_then(Value::as_str)
        .unwrap_or("accepted");
    let mut text = format!("Message accepted.\nTarget: {target}\nDelivery: {delivery}");
    if let Some(event_id) = details.get("eventRecordId").and_then(Value::as_str) {
        text.push_str(&format!("\nEvent ID: {event_id}"));
    }
    text
}

/// Renders the bounded runtime facts that a supervising model needs to
/// coordinate child sessions. Full structured snapshots remain in
/// `ToolResult::details`; provider adapters send this projection through
/// `ToolResult::content`.
fn model_visible_agent_summary(agents: &[AgentSnapshot]) -> String {
    if agents.is_empty() {
        return "Agents: none.".to_string();
    }

    let mut lines = vec!["Agents:".to_string()];
    for agent in agents {
        lines.push(format!("- Agent ID: {}", agent.id));
        lines.push(format!("  Profile: {}", agent.agent));
        lines.push(format!(
            "  Child session ID: {}",
            agent.child_session_id.as_deref().unwrap_or("not launched")
        ));
        lines.push(format!("  State: {}", agent.state.as_str()));
        if let Some(turn_id) = &agent.current_turn_id {
            lines.push(format!("  Current turn ID: {turn_id}"));
        }
        if let Some(report) = &agent.last_report {
            lines.push(format!("  Outcome: {}", report.outcome.as_str()));
            if let Some(turn_id) = &report.turn_id {
                lines.push(format!("  Report turn ID: {turn_id}"));
            }
            lines.push(format!("  Truncated: {}", report.truncated));
            lines.push(format!(
                "  Summary: {}",
                report.summary.replace('\n', "\n    ")
            ));
        }
    }
    lines.join("\n")
}

fn validate_wait(input: &WaitInput) -> Result<(), ToolError> {
    if input.targets.is_empty() || input.targets.len() > 8 {
        return Err(ToolError::InvalidArguments(
            "targets must contain between 1 and 8 exact agent ids".into(),
        ));
    }
    if input.targets.iter().any(|target| target.trim().is_empty()) {
        return Err(ToolError::InvalidArguments(
            "targets must not contain empty ids".into(),
        ));
    }
    let unique = input
        .targets
        .iter()
        .collect::<std::collections::HashSet<_>>();
    if unique.len() != input.targets.len() {
        return Err(ToolError::InvalidArguments(
            "targets must contain unique exact agent ids".into(),
        ));
    }
    if input.timeout_ms.is_some_and(|timeout| timeout > 3_600_000) {
        return Err(ToolError::InvalidArguments(
            "timeoutMs must be at most 3600000".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn six_tools_have_distinct_strict_schemas() {
        let runtime = SubagentRuntime::default();
        let catalog = SubagentCatalog::builtins();
        let kinds = [
            AgentToolKind::Spawn,
            AgentToolKind::SendMessage,
            AgentToolKind::FollowUp,
            AgentToolKind::Wait,
            AgentToolKind::Interrupt,
            AgentToolKind::List,
        ];
        let names = kinds
            .into_iter()
            .map(|kind| {
                AgentTool::new(runtime.clone(), catalog.clone(), 4, kind)
                    .spec()
                    .name
            })
            .collect::<Vec<_>>();
        assert_eq!(
            names,
            [
                "spawn_agent",
                "send_message",
                "followup_task",
                "wait_agent",
                "interrupt_agent",
                "list_agents"
            ]
        );
    }

    #[test]
    fn wait_input_is_bounded_and_exact() {
        assert!(validate_wait(&WaitInput::default()).is_err());
        assert!(
            validate_wait(&WaitInput {
                targets: vec!["same".into(), "same".into()],
                ..WaitInput::default()
            })
            .is_err()
        );
    }

    #[test]
    fn fork_turns_accepts_codex_strings_and_rejects_other_shapes() {
        for value in ["none", "all", "1", "25"] {
            assert!(
                parse::<SpawnInput>(json!({
                    "agent":"worker", "task":"work", "fork_turns":value
                }))
                .is_ok()
            );
        }
        for value in [json!("0"), json!("-1"), json!("recent"), json!(3)] {
            assert!(
                parse::<SpawnInput>(json!({
                    "agent":"worker", "task":"work", "fork_turns":value
                }))
                .is_err()
            );
        }
        assert!(
            parse::<SpawnInput>(json!({
                "agent":"worker", "task":"work", "context":"fork"
            }))
            .is_err()
        );
    }

    #[test]
    fn spawn_model_and_thinking_are_profile_only() {
        let spawn = AgentTool::new(
            SubagentRuntime::default(),
            SubagentCatalog::builtins(),
            4,
            AgentToolKind::Spawn,
        );
        let parameters: Value = serde_json::from_str(spawn.spec().parameters.get()).unwrap();
        let properties = &parameters["properties"];
        assert!(properties.get("model").is_none());
        assert!(properties.get("thinking").is_none());

        for override_field in [json!({"model":"scripted/test"}), json!({"thinking":"low"})] {
            let mut input = json!({"agent":"worker", "task":"work"});
            input
                .as_object_mut()
                .unwrap()
                .extend(override_field.as_object().unwrap().clone());
            assert!(parse::<SpawnInput>(input).is_err());
        }
    }
}
