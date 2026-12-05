use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;

use pi_core::{
    ContentBlock, Environment, Message, ModelSelection, ProviderId, ThinkingLevel, Usage,
};
use pi_plugin::{Plugin, ProviderPlugin, Tool};
use pi_runtime::SystemPrompt;
use pi_session::{
    AgentSessionOptions, CreateSessionOptions, HistoryError, PiSession, SessionInput,
    SessionJournalBackend,
};

use crate::error::PiError;
use crate::harness::{AgentHarness, AgentHarnessBuilder};
use crate::tool::{IntoToolFactory, SharedToolFactory, ToolsetPlugin};

type ProviderRegistration = Box<dyn FnOnce(AgentHarnessBuilder) -> AgentHarnessBuilder + Send>;

/// Flexible model selection accepted by multi-provider [`crate::providers::Catalog::agent`]
/// and [`Agent::builder`]. Accepts `("anthropic", "claude-sonnet-4-5")`, `"anthropic/claude-sonnet-4-5"`,
/// or [`ModelSelection`].
pub trait IntoModelSelection {
    fn into_model_selection(self) -> Result<ModelSelection, PiError>;
}

impl IntoModelSelection for ModelSelection {
    fn into_model_selection(self) -> Result<ModelSelection, PiError> {
        Ok(self)
    }
}

impl<P: Into<ProviderId>, M: Into<pi_core::ModelId>> IntoModelSelection for (P, M) {
    fn into_model_selection(self) -> Result<ModelSelection, PiError> {
        Ok(ModelSelection::new(self.0, self.1))
    }
}

impl IntoModelSelection for &str {
    fn into_model_selection(self) -> Result<ModelSelection, PiError> {
        let (provider, model) = self
            .split_once('/')
            .filter(|(provider, model)| !provider.trim().is_empty() && !model.trim().is_empty())
            .ok_or_else(|| PiError::InvalidModelSelection(self.to_owned()))?;
        Ok(ModelSelection::new(provider.trim(), model.trim()))
    }
}

impl IntoModelSelection for String {
    fn into_model_selection(self) -> Result<ModelSelection, PiError> {
        self.as_str().into_model_selection()
    }
}

/// Rig-style fluent builder assembling a pure programmable [`Agent`].
pub struct AgentBuilder {
    model: ModelSelection,
    preamble: SystemPrompt,
    thinking_level: ThinkingLevel,
    max_tool_iterations: Option<usize>,
    active_tools: Option<Vec<String>>,
    session_options: AgentSessionOptions,
    tools: Vec<SharedToolFactory>,
    #[cfg(feature = "skills")]
    skills: Vec<pi_plugin_skills::SkillInfo>,
    #[cfg(feature = "prompts")]
    prompt_templates: Vec<pi_plugin_prompts::PromptTemplate>,
    #[cfg(feature = "tool-images")]
    normalize_tool_images: bool,
    harness_transforms: Vec<ProviderRegistration>,
}

impl AgentBuilder {
    pub(crate) fn new(model: ModelSelection) -> Self {
        Self {
            model,
            preamble: SystemPrompt::Final(String::new()),
            thinking_level: ThinkingLevel::Off,
            max_tool_iterations: None,
            active_tools: None,
            session_options: AgentSessionOptions::default(),
            tools: Vec::new(),
            #[cfg(feature = "skills")]
            skills: Vec::new(),
            #[cfg(feature = "prompts")]
            prompt_templates: Vec::new(),
            #[cfg(feature = "tool-images")]
            normalize_tool_images: true,
            harness_transforms: Vec::new(),
        }
    }

    pub(crate) fn with_harness_transform<F>(mut self, transform: F) -> Self
    where
        F: FnOnce(AgentHarnessBuilder) -> AgentHarnessBuilder + Send + 'static,
    {
        self.harness_transforms.push(Box::new(transform));
        self
    }

    /// Attaches generation-scoped domain environment metadata and typed extensions.
    pub fn env(self, env: Environment) -> Self {
        self.with_harness_transform(move |builder| builder.env(env))
    }

    /// Sets the agent's system prompt (preamble).
    pub fn preamble(mut self, preamble: impl Into<String>) -> Self {
        self.preamble = SystemPrompt::Final(preamble.into());
        self
    }

    /// Alias for [`Self::preamble`], accepting static or dynamic [`SystemPrompt`] factories.
    pub fn system_prompt(mut self, prompt: SystemPrompt) -> Self {
        self.preamble = prompt;
        self
    }

    /// Configures extended thinking effort for reasoning-capable models.
    pub fn thinking(mut self, level: ThinkingLevel) -> Self {
        self.thinking_level = level;
        self
    }

    /// Caps the maximum number of tool-calling turns per prompt (`None` = unlimited).
    pub fn max_tool_iterations(mut self, limit: Option<usize>) -> Self {
        self.max_tool_iterations = limit;
        self
    }

    /// Restricts the initially active tool names (`None` = all registered tools active).
    pub fn active_tools<I, S>(mut self, tools: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.active_tools = Some(tools.into_iter().map(Into::into).collect());
        self
    }

    ///Overrides advanced session options (compaction, retry policy, etc.).
    pub fn session_options(mut self, options: AgentSessionOptions) -> Self {
        self.session_options = options;
        self
    }

    /// Registers a `#[pi::tool]` item, [`crate::ToolFn`], or `Clone` [`Tool`] implementation.
    pub fn tool(mut self, tool: impl IntoToolFactory) -> Self {
        self.tools.push(tool.into_tool_factory());
        self
    }

    /// Registers a pre-built shared [`Tool`] instance across generations.
    pub fn shared_tool(mut self, tool: Arc<dyn Tool>) -> Self {
        self.tools.push(Arc::new(move || Arc::clone(&tool)));
        self
    }

    /// Registers a fallible or non-`Clone` [`Tool`] factory rebuilt per generation.
    pub fn tool_factory<F, T>(mut self, factory: F) -> Self
    where
        F: Fn() -> T + Send + Sync + 'static,
        T: Tool + 'static,
    {
        self.tools
            .push(Arc::new(move || Arc::new(factory()) as Arc<dyn Tool>));
        self
    }

    /// Registers a cloneable unified Agent/Session [`Plugin`] rebuilt for every generation.
    pub fn plugin<P>(self, plugin: P) -> Self
    where
        P: Plugin + Clone + 'static,
    {
        self.plugin_factory(move || plugin.clone())
    }

    /// Registers a unified Agent/Session [`Plugin`] factory.
    pub fn plugin_factory<F, P>(self, factory: F) -> Self
    where
        F: Fn() -> P + Send + Sync + 'static,
        P: Plugin + 'static,
    {
        self.with_harness_transform(move |builder| builder.plugin_factory(factory))
    }

    /// Registers a fallible unified Agent/Session [`Plugin`] factory.
    pub fn try_plugin<F, P, E>(self, factory: F) -> Self
    where
        F: Fn() -> Result<P, E> + Send + Sync + 'static,
        P: Plugin + 'static,
        E: fmt::Display,
    {
        self.with_harness_transform(move |builder| builder.try_plugin(factory))
    }

    /// Registers an additional [`ProviderPlugin`] factory onto the harness.
    pub fn provider<F, P>(self, factory: F) -> Self
    where
        F: Fn() -> P + Send + Sync + 'static,
        P: ProviderPlugin + 'static,
    {
        self.with_harness_transform(move |builder| builder.provider_factory(factory))
    }

    /// Registers a fallible [`ProviderPlugin`] factory onto the harness.
    pub fn try_provider<F, P, E>(self, factory: F) -> Self
    where
        F: Fn() -> Result<P, E> + Send + Sync + 'static,
        P: ProviderPlugin + 'static,
        E: fmt::Display,
    {
        self.with_harness_transform(move |builder| builder.try_provider(factory))
    }

    /// Attaches an in-memory [`pi_plugin_skills::SkillInfo`] (such as `Skill::inline(...)`).
    #[cfg(feature = "skills")]
    pub fn skill(mut self, skill: pi_plugin_skills::SkillInfo) -> Self {
        self.skills.push(skill);
        self
    }

    /// Attaches multiple in-memory [`pi_plugin_skills::SkillInfo`] definitions.
    #[cfg(feature = "skills")]
    pub fn skills<I>(mut self, skills: I) -> Self
    where
        I: IntoIterator<Item = pi_plugin_skills::SkillInfo>,
    {
        self.skills.extend(skills);
        self
    }

    /// Attaches an in-memory [`pi_plugin_prompts::PromptTemplate`].
    #[cfg(feature = "prompts")]
    pub fn prompt_template(mut self, template: pi_plugin_prompts::PromptTemplate) -> Self {
        self.prompt_templates.push(template);
        self
    }

    /// Enables built-in subagent orchestration tools (`spawn_agent`, `wait_agent`, etc.)
    /// backed by caller-supplied or default [`pi_plugin_subagents::SubagentRuntime`].
    #[cfg(feature = "subagents")]
    pub fn builtin_subagents(self) -> Self {
        let runtime = pi_plugin_subagents::SubagentRuntime::default();
        self.plugin_factory(move || pi_plugin_subagents::SubagentsPlugin::new(runtime.clone()))
    }

    /// Enables subagent orchestration with custom in-memory [`pi_plugin_subagents::SubagentProfile`]s.
    #[cfg(feature = "subagents")]
    pub fn subagents<I>(self, profiles: I) -> Self
    where
        I: IntoIterator<Item = pi_plugin_subagents::SubagentProfile>,
    {
        let runtime = pi_plugin_subagents::SubagentRuntime::default();
        let profiles: Vec<_> = profiles.into_iter().collect();
        self.try_plugin(move || {
            pi_plugin_subagents::SubagentsPlugin::from_profiles(runtime.clone(), profiles.clone())
        })
    }

    /// Controls automatic normalization of multimodal tool-result images (`true` by default).
    #[cfg(feature = "tool-images")]
    pub fn normalize_tool_images(mut self, enabled: bool) -> Self {
        self.normalize_tool_images = enabled;
        self
    }

    /// Finalizes the immutable [`Agent`] over a shared [`AgentHarness`].
    pub fn build(self) -> Agent {
        let mut builder = AgentHarness::builder(self.model, "")
            .system_prompt(self.preamble)
            .thinking_level(self.thinking_level)
            .session_options(self.session_options);
        if let Some(limit) = self.max_tool_iterations {
            builder = builder.max_tool_iterations(Some(limit));
        }
        if let Some(active) = self.active_tools {
            builder = builder.active_tools(active);
        }
        if !self.tools.is_empty() {
            let tools = self.tools;
            builder = builder.plugin_factory(move || ToolsetPlugin::new(tools.clone()));
        }
        #[cfg(feature = "skills")]
        if !self.skills.is_empty() {
            let skills = self.skills;
            builder = builder.plugin_factory(move || {
                pi_plugin_skills::SkillsPlugin::from_skills(skills.clone())
            });
        }
        #[cfg(feature = "prompts")]
        if !self.prompt_templates.is_empty() {
            let templates = self.prompt_templates;
            builder = builder.plugin_factory(move || {
                pi_plugin_prompts::PromptTemplatesPlugin::from_templates(templates.clone())
            });
        }
        #[cfg(feature = "tool-images")]
        if self.normalize_tool_images {
            builder =
                builder.plugin_factory(pi_plugin_tool_images::ToolResultImageNormalizer::default);
        }
        for transform in self.harness_transforms {
            builder = transform(builder);
        }
        Agent {
            harness: builder.build(),
        }
    }
}

/// Programmable, domain-neutral AI agent supporting both stateless one-shot [`Self::prompt`]
/// calls and stateful/persisted [`Self::session`] conversations.
pub struct Agent {
    harness: AgentHarness,
}

impl Agent {
    /// Starts an [`AgentBuilder`] for custom or scripted [`ProviderPlugin`] setups.
    pub fn builder(model: impl IntoModelSelection) -> Result<AgentBuilder, PiError> {
        Ok(AgentBuilder::new(model.into_model_selection()?))
    }

    /// Executes a stateless one-shot prompt on a pathless ephemeral session and returns the
    /// assistant's response, closing the ephemeral session before returning.
    pub async fn prompt(&self, input: impl Into<SessionInput>) -> Result<PromptResponse, PiError> {
        let session = self
            .harness
            .sessions()
            .create_session(CreateSessionOptions::ephemeral())
            .await?;
        let run_result = run_prompt_on_session(&session, input.into()).await;
        let close_result = self.harness.sessions().close_session(&session).await;
        let response = run_result?;
        close_result?;
        Ok(response)
    }

    /// Configures and opens a multi-turn [`AgentSessionHandle`] (ephemeral in-memory by default,
    /// or backed by a custom [`SessionJournalBackend`] / `.jsonl` path).
    pub fn session(&self) -> SessionBuilder<'_> {
        SessionBuilder {
            agent: self,
            options: CreateSessionOptions::ephemeral(),
        }
    }

    /// Escape hatch to the underlying [`AgentHarness`] and [`crate::MultiSessionManager`].
    pub fn harness(&self) -> &AgentHarness {
        &self.harness
    }

    /// Gracefully shuts down all active sessions managed by this agent.
    pub async fn shutdown(&self) -> Result<(), PiError> {
        self.harness.sessions().shutdown().await?;
        Ok(())
    }
}

/// Builder for opening a multi-turn or custom-persisted [`AgentSessionHandle`].
pub struct SessionBuilder<'a> {
    agent: &'a Agent,
    options: CreateSessionOptions,
}

impl<'a> SessionBuilder<'a> {
    /// Attaches a custom [`SessionJournalBackend`] (e.g. Postgres, Redis, or object store).
    pub fn journal<F, B>(mut self, factory: F) -> Self
    where
        F: Fn() -> Result<B, HistoryError> + Send + Sync + 'static,
        B: SessionJournalBackend + 'static,
    {
        let mut next = CreateSessionOptions::backend(factory);
        next.session_id = self.options.session_id;
        next.parent_session = self.options.parent_session;
        next.parent_session_id = self.options.parent_session_id;
        next.parent_reference = self.options.parent_reference;
        next.metadata = self.options.metadata;
        next.wire_fields = self.options.wire_fields;
        next.generation_overlay = self.options.generation_overlay;
        self.options = next;
        self
    }

    /// Persists the session as a local deferred Pi v4 `.jsonl` file.
    pub fn jsonl_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.options = self.options.jsonl_path(path);
        self
    }

    pub fn session_id(mut self, id: impl Into<String>) -> Self {
        self.options = self.options.session_id(id.into());
        self
    }

    pub fn metadata(mut self, metadata: serde_json::Map<String, serde_json::Value>) -> Self {
        self.options = self.options.metadata(metadata);
        self
    }

    /// Attaches a session-local [`Plugin`] rebuilt across generation reloads.
    pub fn plugin<P>(self, plugin: P) -> Self
    where
        P: Plugin + Clone + 'static,
    {
        self.plugin_factory(move || plugin.clone())
    }

    /// Attaches a session-local [`Plugin`] factory rebuilt across generation reloads.
    pub fn plugin_factory<F, P>(mut self, factory: F) -> Self
    where
        F: Fn() -> P + Send + Sync + 'static,
        P: Plugin + 'static,
    {
        self.options.generation_overlay = std::mem::take(&mut self.options.generation_overlay)
            .with_plugin(move || Arc::new(factory()) as Arc<dyn Plugin>);
        self
    }

    pub async fn open(self) -> Result<AgentSessionHandle, PiError> {
        let session = self
            .agent
            .harness
            .sessions()
            .create_session(self.options)
            .await?;
        Ok(AgentSessionHandle { session })
    }
}

/// High-level handle to a live multi-turn [`PiSession`].
#[derive(Clone)]
pub struct AgentSessionHandle {
    session: PiSession,
}

impl AgentSessionHandle {
    pub fn id(&self) -> String {
        self.session.id()
    }

    pub async fn prompt(&self, input: impl Into<SessionInput>) -> Result<PromptResponse, PiError> {
        run_prompt_on_session(&self.session, input.into()).await
    }

    pub async fn reload(&self) -> Result<(), PiError> {
        self.session.reload().await?;
        Ok(())
    }

    pub fn raw(&self) -> &PiSession {
        &self.session
    }
}

/// Ergonomic outcome returned by [`Agent::prompt`] and [`AgentSessionHandle::prompt`].
#[derive(Debug, Clone)]
pub struct PromptResponse {
    text: String,
    messages: Vec<Message>,
    usage: Usage,
}

impl PromptResponse {
    /// Concatenated text of the final assistant message in the turn.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Alias matching `rig`'s `response.output()` spelling.
    pub fn output(&self) -> &str {
        &self.text
    }

    /// Complete transcript messages snapshot after the turn completed.
    pub fn messages(&self) -> &[Message] {
        &self.messages
    }

    /// Aggregated token usage across assistant messages in the session snapshot.
    pub fn usage(&self) -> &Usage {
        &self.usage
    }
}

impl fmt::Display for PromptResponse {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.text)
    }
}

async fn run_prompt_on_session(
    session: &PiSession,
    input: SessionInput,
) -> Result<PromptResponse, PiError> {
    let current = session.current();
    let baseline_len = current.snapshot().agent.messages.len();
    current.prompt(input).await?;
    let snapshot = current.snapshot();
    let messages = (*snapshot.agent.messages).clone();
    let new_messages = messages.get(baseline_len..).unwrap_or(&messages);
    let text = new_messages
        .iter()
        .rev()
        .find_map(|message| match message {
            Message::Assistant(assistant) => Some(extract_assistant_text(&assistant.content)),
            _ => None,
        })
        .unwrap_or_default();
    let mut usage = Usage::default();
    for message in new_messages {
        if let Message::Assistant(assistant) = message {
            usage.input += assistant.usage.input;
            usage.output += assistant.usage.output;
            usage.cache_read += assistant.usage.cache_read;
            usage.cache_write += assistant.usage.cache_write;
            usage.total_tokens += assistant.usage.total_tokens;
        }
    }
    Ok(PromptResponse {
        text,
        messages,
        usage,
    })
}

fn extract_assistant_text(blocks: &[ContentBlock]) -> String {
    let mut parts = Vec::new();
    for block in blocks {
        if let ContentBlock::Text(text) = block
            && !text.text.is_empty()
        {
            parts.push(text.text.as_str());
        }
    }
    parts.join("\n")
}
