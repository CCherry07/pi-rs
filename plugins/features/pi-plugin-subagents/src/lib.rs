#![forbid(unsafe_code)]

mod catalog;
mod collaboration;
mod commands;
mod config;
mod fork_context;
mod launch_context;
mod launch_plan;
mod presentation;
mod profiles;
mod runtime;
#[cfg(test)]
mod session;
mod skills;
mod tool;

use std::sync::Arc;

use pi_core::{ContentBlock, Message, PluginId};
use pi_plugin::{
    AgentPluginContext, BeforeAgentStartEvent, BeforeAgentStartPatch, Plugin, PluginError,
    RegisterContext,
};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::value::RawValue;

use crate::catalog::SubagentCatalog;
use crate::config::load_max_depth;
use crate::profiles::specialized_system_prompt;
use crate::runtime::run_marker;
use crate::tool::{AgentTool, AgentToolKind};

pub use crate::catalog::{SubagentCatalogError, SubagentLoaderOptions, SubagentProfileOrigin};
pub use crate::profiles::{SubagentProfile, SystemPromptMode};
pub use crate::runtime::SubagentRuntime;
pub use crate::skills::SubagentSkillPromptProjector;
use pi_plugin::{
    NoticeLevel, SessionExecutionOrigin, SessionPluginContext, SessionShutdownEvent,
    SessionStartEvent,
};

fn raw_json<T>(value: &T) -> Arc<RawValue>
where
    T: Serialize + ?Sized,
{
    Arc::from(serde_json::value::to_raw_value(value).expect("JSON value serializes as raw JSON"))
}

fn parse_json<T>(raw: &RawValue) -> serde_json::Result<T>
where
    T: DeserializeOwned,
{
    let mut deserializer = serde_json::Deserializer::from_str(raw.get());
    deserializer.disable_recursion_limit();
    T::deserialize(&mut deserializer)
}

#[cfg(test)]
mod raw_json_tests {
    use serde_json::json;

    #[test]
    fn shared_raw_json_helpers_round_trip_typed_values() {
        let raw = super::raw_json(&json!({"agentId":"child","state":"running"}));
        let value: serde_json::Value = super::parse_json(&raw).unwrap();

        assert_eq!(value, json!({"agentId":"child","state":"running"}));
    }
}

/// First-party delegation policy layered over the product's generic isolated
/// session capability.
///
/// The shared runtime owns recursive lineage and budgets. Each runtime
/// generation gets a fresh plugin instance backed by that same state.
pub struct SubagentsPlugin {
    runtime: SubagentRuntime,
    catalog: SubagentCatalog,
    max_depth: usize,
}

impl SubagentsPlugin {
    pub fn new(runtime: SubagentRuntime) -> Self {
        let max_depth = runtime.default_max_depth();
        Self {
            runtime,
            catalog: SubagentCatalog::builtins(),
            max_depth,
        }
    }

    /// Constructs a subagent plugin from an explicit in-memory profile list (replacing builtins)
    /// without reading `.pi/agents/` directories on disk.
    pub fn from_profiles(
        runtime: SubagentRuntime,
        profiles: impl IntoIterator<Item = SubagentProfile>,
    ) -> Result<Self, SubagentCatalogError> {
        let max_depth = runtime.default_max_depth();
        Ok(Self {
            runtime,
            catalog: SubagentCatalog::from_profiles(profiles)?,
            max_depth,
        })
    }

    /// Constructs a subagent plugin by merging explicit in-memory profiles onto built-in roles.
    pub fn with_profiles(
        runtime: SubagentRuntime,
        additional_profiles: impl IntoIterator<Item = SubagentProfile>,
    ) -> Result<Self, SubagentCatalogError> {
        let max_depth = runtime.default_max_depth();
        Ok(Self {
            runtime,
            catalog: SubagentCatalog::with_profiles(additional_profiles)?,
            max_depth,
        })
    }

    pub fn with_max_depth(mut self, max_depth: usize) -> Self {
        self.max_depth = max_depth;
        self
    }

    pub fn load(
        runtime: SubagentRuntime,
        options: SubagentLoaderOptions,
    ) -> Result<Self, SubagentCatalogError> {
        let max_depth = load_max_depth(&options)?;
        Ok(Self {
            runtime,
            catalog: SubagentCatalog::load(&options)?,
            max_depth,
        })
    }
}

impl Default for SubagentsPlugin {
    fn default() -> Self {
        Self::new(SubagentRuntime::default())
    }
}

#[pi_plugin::plugin]
impl Plugin for SubagentsPlugin {
    fn id(&self) -> PluginId {
        PluginId::new("subagents")
    }

    fn register(&self, context: &mut RegisterContext<'_>) -> pi_plugin::Result<()> {
        for kind in [
            AgentToolKind::Spawn,
            AgentToolKind::SendMessage,
            AgentToolKind::FollowUp,
            AgentToolKind::Wait,
            AgentToolKind::Interrupt,
            AgentToolKind::List,
        ] {
            context.register_tool(Arc::new(AgentTool::new(
                self.runtime.clone(),
                self.catalog.clone(),
                self.max_depth,
                kind,
            )))?;
        }
        commands::register_commands(context, &self.runtime)?;
        let presenter = Arc::new(presentation::SubagentPresenter::new(self.runtime.clone()));
        let tool_presenter: Arc<dyn pi_plugin::ToolPresenter> = presenter.clone();
        let message_presenter: Arc<dyn pi_plugin::MessagePresenter> = presenter;
        context.register_tool_presenter(tool_presenter);
        context.register_message_presenter(message_presenter);
        Ok(())
    }

    async fn before_agent_start(
        &self,
        context: AgentPluginContext,
        event: BeforeAgentStartEvent,
    ) -> Result<BeforeAgentStartPatch, PluginError> {
        let session_id = context.session.id()?;
        self.runtime
            .bind_session(session_id.clone(), context.session.clone());
        let has_spawn_agent = event.active_tools.iter().any(|tool| tool == "spawn_agent");
        let assignment =
            if let Some((agent_id, profile)) = self.runtime.assignment_for_session(&session_id) {
                Some((agent_id, profile))
            } else if let Some(run_id) = marker_from_messages(&event.input_messages) {
                let profile = self
                    .runtime
                    .bind_child(run_id, &session_id)
                    .map_err(|error| PluginError::Hook {
                        source_path: None,
                        plugin_id: PluginId::new("subagents"),
                        hook: "before_agent_start",
                        message: error.to_string(),
                    })?;
                Some((run_id.to_string(), profile))
            } else {
                if let Some(state) = &event.prompt_state {
                    if let Some(next_state) = state
                        .set_section("subagents", has_spawn_agent.then_some(PARENT_GUIDANCE))
                        .map_err(PluginError::Failure)?
                    {
                        return Ok(BeforeAgentStartPatch {
                            prompt_state: Some(next_state),
                            ..BeforeAgentStartPatch::default()
                        });
                    }
                    if state.is_explicitly_forced() || !has_spawn_agent {
                        return Ok(BeforeAgentStartPatch::default());
                    }
                    return Ok(BeforeAgentStartPatch {
                        prompt_state: Some(state.with_transient_suffix(PARENT_GUIDANCE)),
                        ..BeforeAgentStartPatch::default()
                    });
                }
                if !has_spawn_agent {
                    return Ok(BeforeAgentStartPatch::default());
                }
                return Ok(BeforeAgentStartPatch {
                    prompt_state: None,
                    prompt_contributions: Vec::new(),
                    system_prompt: Some(format!("{}\n\n{}", event.system_prompt, PARENT_GUIDANCE)),
                    messages: Vec::new(),
                });
            };
        let (agent_id, profile) = assignment.expect("assigned child");
        let transform_id = format!("subagent:{agent_id}");
        let specialize = move |base: &str| {
            let mut prompt = specialized_system_prompt(base, &profile);
            prompt.push_str("\n\n");
            prompt.push_str(&format!(
                "Collaboration identity: your exact agent id is {agent_id}. Use send_message with target \"parent\" to report information without ending your task. Use wait_agent only when your task genuinely depends on another agent or a parent message."
            ));
            if profile.allow_nested_subagents && has_spawn_agent {
                prompt.push_str("\n\n");
                prompt.push_str(PARENT_GUIDANCE);
            }
            prompt
        };
        if let Some(state) = &event.prompt_state {
            if state.is_explicitly_forced() {
                return Ok(BeforeAgentStartPatch::default());
            }
            return Ok(BeforeAgentStartPatch {
                prompt_state: Some(state.with_transient_transform(
                    transform_id,
                    true,
                    Arc::new(specialize),
                )),
                ..BeforeAgentStartPatch::default()
            });
        }
        Ok(BeforeAgentStartPatch {
            prompt_state: None,
            prompt_contributions: Vec::new(),
            system_prompt: Some(specialize(&event.system_prompt)),
            messages: Vec::new(),
        })
    }

    async fn context(
        &self,
        context: AgentPluginContext,
        event: pi_plugin::ContextEvent,
    ) -> Result<pi_plugin::ContextPatch, PluginError> {
        let session_id = context.session.id()?;
        let messages = Arc::unwrap_or_clone(event.messages);
        let messages = if let Some((run_id, _)) = self.runtime.assignment_for_session(&session_id) {
            fork_context::project_inherited_messages(messages, &run_id)
        } else {
            messages
        };
        Ok(pi_plugin::ContextPatch {
            messages: Some(
                self.runtime
                    .project_collaboration_context(&session_id, messages),
            ),
        })
    }

    async fn session_start(
        &self,
        context: &SessionPluginContext,
        _event: &SessionStartEvent,
    ) -> Result<(), PluginError> {
        let session_id = context.identity().id.clone();
        self.runtime.register_session(
            session_id.clone(),
            context.identity().path.clone(),
            context.session.clone(),
        );
        if context.session.execution_origin()? == SessionExecutionOrigin::User
            && let Err(error) = self.runtime.begin_recovery(&session_id)
        {
            let _ = context.ui.notify(
                NoticeLevel::Warning,
                format!("Subagent recovery state was ignored: {error}"),
            );
        }
        Ok(())
    }

    async fn session_shutdown(
        &self,
        context: &SessionPluginContext,
        _event: &SessionShutdownEvent,
    ) -> Result<(), PluginError> {
        self.runtime.close_owner(&context.identity().id);
        self.runtime.drain_monitors(&context.identity().id).await;
        self.runtime.forget_session(&context.identity().id);
        Ok(())
    }
}

const PARENT_GUIDANCE: &str = "Agent collaboration: spawn_agent submits one child asynchronously and returns a stable exact agent id; work beyond the root concurrency limit waits in FIFO order. Use fork_turns none, all, or a positive integer string when the child needs fresh, complete, or bounded recent conversation context. By default each bounded task report automatically rejoins your context; set detached only when no automatic report is wanted. Children share the current working directory and filesystem, so assign disjoint write ownership when launching parallel editors. Launch independent children in the same response for parallel work. Child model and thinking are defined by the selected agent profile; an omitted profile setting inherits the current parent selection. Use wait_agent mode:any as a race, or mode:all as a barrier when your next decision depends on completion; timeout only yields a snapshot and never cancels work. Re-plan after every result or message. Use send_message for information, followup_task to reuse a child's session, interrupt_agent to stop only its active turn, and list_agents for the current tree. Conditions and loops remain your decisions; there is no workflow or graph language.";

fn marker_from_messages(messages: &[Message]) -> Option<&str> {
    messages.iter().find_map(|message| {
        let Message::User(message) = message else {
            return None;
        };
        message.content.iter().find_map(|content| {
            let ContentBlock::Text(text) = content else {
                return None;
            };
            run_marker(&text.text)
        })
    })
}

#[cfg(test)]
mod tests {
    use pi_core::{TextContent, UserMessage};

    use super::*;

    #[test]
    fn marker_discovery_ignores_ordinary_parent_messages() {
        let messages = [Message::User(UserMessage {
            content: vec![ContentBlock::Text(TextContent::new("ordinary task"))],
            timestamp_ms: 0,
        })];
        assert_eq!(marker_from_messages(&messages), None);
    }

    #[tokio::test]
    async fn before_agent_start_respects_prior_hook_active_tools() {
        struct DropSpawnAgentHook;

        #[pi_plugin::plugin]
        impl Plugin for DropSpawnAgentHook {
            fn id(&self) -> PluginId {
                PluginId::new("drop-spawn-agent")
            }

            async fn before_agent_start(
                &self,
                _context: AgentPluginContext,
                event: BeforeAgentStartEvent,
            ) -> Result<BeforeAgentStartPatch, PluginError> {
                let next_state = event
                    .prompt_state
                    .as_ref()
                    .unwrap()
                    .with_active_tools(&[])
                    .map_err(PluginError::Failure)?;
                Ok(BeforeAgentStartPatch {
                    prompt_state: Some(next_state),
                    ..BeforeAgentStartPatch::default()
                })
            }
        }

        let scripted = pi_test_support::ScriptedProviderPlugin::scripted([
            pi_test_support::ScriptedTurn::Text("ok".into()),
        ]);
        let provider = scripted.provider();
        let access = Arc::new(pi_session::PiPluginContext::new(
            pi_plugin::PresentationMode::Print,
            pi_session::PluginContextBinding::new(),
        ));
        let runtime = pi_runtime::PiRuntime::builder()
            .system_prompt(pi_runtime::SystemPrompt::dynamic(
                |_: &pi_core::Environment| {
                    Ok::<_, String>(pi_runtime::PreparedSystemPrompt::new(
                        |_: pi_runtime::PromptContext<'_>| {
                            Ok(pi_runtime::PromptOutput {
                                system_prompt: "base".into(),
                                ..pi_runtime::PromptOutput::default()
                            })
                        },
                    ))
                },
            ))
            .plugin_context(access.clone())
            .plugin(DropSpawnAgentHook)
            .plugin(SubagentsPlugin::new(SubagentRuntime::default()))
            .provider(scripted)
            .agent_options(pi_agent::AgentOptions {
                active_tools: vec!["spawn_agent".into()],
                ..pi_agent::AgentOptions::default()
            })
            .build()
            .unwrap();
        let session = pi_session::AgentSession::create_ephemeral(
            runtime,
            pi_session::AgentSessionOptions::default(),
        )
        .await
        .unwrap();
        access.bind_generation_session(session.clone());

        session.prompt("hello").await.unwrap();
        let request = &provider.requests()[0];
        assert_eq!(request.system_prompt, "base");
        assert!(!request.system_prompt.contains("Agent collaboration:"));
        session.shutdown().await;
    }
}
