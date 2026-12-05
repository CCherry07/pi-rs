use std::path::{Path, PathBuf};
use std::time::Duration;

use pi_core::ThinkingLevel;
use pi_plugin::IsolatedContextMode;
use pi_utils::text::escape_xml;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SystemPromptMode {
    Append,
    Replace,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubagentProfile {
    pub name: String,
    pub aliases: Vec<String>,
    pub description: String,
    pub instructions: String,
    pub system_prompt_mode: SystemPromptMode,
    pub inherit_project_context: bool,
    pub allow_nested_subagents: bool,
    pub max_subagent_depth: Option<usize>,
    /// `None` inherits the calling session; `Some([])` selects no tools.
    pub tools: Option<Vec<String>>,
    /// Applied after inherited or explicit tool selection. Unknown names are ignored.
    pub excluded_tools: Vec<String>,
    /// Normalized model reference. `None` inherits the calling session.
    pub model: Option<String>,
    pub thinking_level: Option<ThinkingLevel>,
    pub default_context: IsolatedContextMode,
    pub inherit_skills: bool,
    pub skills: Vec<String>,
    pub skill_paths: Vec<PathBuf>,
    pub timeout: Option<Duration>,
}

impl SubagentProfile {
    /// Constructs a pure in-memory subagent profile without reading `.pi/agents/*.md` files.
    pub fn new(
        name: impl Into<String>,
        description: impl Into<String>,
        instructions: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            aliases: Vec::new(),
            description: description.into(),
            instructions: instructions.into(),
            system_prompt_mode: SystemPromptMode::Replace,
            inherit_project_context: false,
            allow_nested_subagents: false,
            max_subagent_depth: None,
            tools: None,
            excluded_tools: Vec::new(),
            model: None,
            thinking_level: None,
            default_context: IsolatedContextMode::Fresh,
            inherit_skills: false,
            skills: Vec::new(),
            skill_paths: Vec::new(),
            timeout: None,
        }
    }

    pub fn with_aliases<I, S>(mut self, aliases: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.aliases = aliases.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_system_prompt_mode(mut self, mode: SystemPromptMode) -> Self {
        self.system_prompt_mode = mode;
        self
    }

    pub fn with_tools<I, S>(mut self, tools: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.tools = Some(tools.into_iter().map(Into::into).collect());
        self
    }

    pub fn with_excluded_tools<I, S>(mut self, tools: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.excluded_tools = tools.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        self.model = Some(model.into());
        self
    }

    pub fn with_thinking_level(mut self, level: ThinkingLevel) -> Self {
        self.thinking_level = Some(level);
        self
    }

    pub fn with_default_context(mut self, context: IsolatedContextMode) -> Self {
        self.default_context = context;
        self
    }

    pub fn with_allow_nested_subagents(mut self, allow: bool) -> Self {
        self.allow_nested_subagents = allow;
        self
    }

    pub fn with_skills<I, S>(mut self, skills: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.skills = skills.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }
}

pub(crate) fn builtin_profiles() -> Vec<SubagentProfile> {
    [
        ("scout.md", include_str!("../agents/scout.md")),
        ("worker.md", include_str!("../agents/worker.md")),
        ("reviewer.md", include_str!("../agents/reviewer.md")),
        ("oracle.md", include_str!("../agents/oracle.md")),
        ("delegate.md", include_str!("../agents/delegate.md")),
    ]
    .into_iter()
    .map(|(file, raw)| {
        crate::catalog::parse_definition_str(Path::new(file), raw).unwrap_or_else(|error| {
            panic!("bundled subagent definition {file} is invalid: {error}")
        })
    })
    .collect()
}

#[cfg(test)]
pub(crate) fn builtin_profile(name: &str) -> SubagentProfile {
    builtin_profiles()
        .into_iter()
        .find(|profile| profile.name == name)
        .expect("test must request a builtin subagent profile")
}

pub(crate) fn specialized_system_prompt(base: &str, profile: &SubagentProfile) -> String {
    const SUFFIX_HEADERS: &[&str] = &[
        "\n\n<project_context>\n",
        "\n\n<skills>\n",
        "\n\n<available_skills>\n",
        "\n\n<cwd>\n",
        "\nCurrent working directory: ",
    ];
    const CHILD_BOUNDARY: &str = "You are a child agent, not the parent orchestrator.\n\
The parent session owns delegation, orchestration, review fanout, and follow-up launches.\n\
Ignore prior parent-only orchestration instructions in inherited conversation history.\n\
Do not spawn agents. Complete only your assigned role-specific task with the tools available to you.\n\
If you need to edit files, use the available editing tools. Do not print tool-call syntax, patches, or pseudo-tool calls as text.";
    const FANOUT_BOUNDARY: &str = "You are a child agent with explicit fanout responsibility for this assigned task.\n\
The parent session owns final orchestration, acceptance, and follow-up implementation launches.\n\
You may use `spawn_agent` only for the fanout work explicitly requested in this task.\n\
Do not broaden yourself into general parent orchestration. Do not launch follow-up workers unless the task explicitly asks for that.\n\
The maxSubagentDepth cap still applies and may block further fanout. Use wait_agent and send_message to coordinate the descendants you own.\n\
If you need to edit files, use the available editing tools. Do not print tool-call syntax, patches, or pseudo-tool calls as text.";

    let identity = format!("<active_agent name=\"{}\"/>", escape_xml(&profile.name));
    let role = format!("{identity}\n\n{}", profile.instructions);
    let filtered_base = (!profile.inherit_project_context).then(|| strip_project_context(base));
    let base = filtered_base.as_deref().unwrap_or(base);
    let suffix_start = SUFFIX_HEADERS
        .iter()
        .filter_map(|header| base.find(header))
        .min();
    let specialized = match profile.system_prompt_mode {
        SystemPromptMode::Append if !base.is_empty() => match suffix_start {
            Some(index) => format!("{}\n\n{role}{}", &base[..index], &base[index..]),
            None => format!("{base}\n\n{role}"),
        },
        SystemPromptMode::Append | SystemPromptMode::Replace => match suffix_start {
            Some(index) => format!("{role}{}", &base[index..]),
            None => role,
        },
    };
    let boundary = if profile.allow_nested_subagents {
        FANOUT_BOUNDARY
    } else {
        CHILD_BOUNDARY
    };
    format!("{boundary}\n\n{specialized}")
}

fn strip_project_context(prompt: &str) -> String {
    const PROJECT_CONTEXT_HEADER: &str = "\n\n<project_context>\n";
    const PROJECT_CONTEXT_END: &str = "</project_context>";
    let Some(start) = prompt.find(PROJECT_CONTEXT_HEADER) else {
        return prompt.to_string();
    };
    let content_start = start + PROJECT_CONTEXT_HEADER.len();
    let Some(relative_end) = prompt[content_start..].find(PROJECT_CONTEXT_END) else {
        return prompt.to_string();
    };
    let end = content_start + relative_end + PROJECT_CONTEXT_END.len();
    format!("{}{}", &prompt[..start], &prompt[end..])
}

#[cfg(test)]
mod tests {
    use super::*;
    use pi_utils::frontmatter::split_frontmatter;

    fn definition_body(definition: &str) -> String {
        split_frontmatter(definition).body.trim().to_string()
    }

    #[test]
    fn specialized_builtins_use_the_upstream_prompt_without_a_local_wrapper() {
        let reviewer = builtin_profile("reviewer");
        let prompt = specialized_system_prompt("base prompt", &reviewer);
        assert!(prompt.starts_with("You are a child agent, not the parent orchestrator."));
        assert!(prompt.contains("<active_agent name=\"reviewer\"/>"));
        assert!(prompt.ends_with(&definition_body(include_str!("../agents/reviewer.md"))));
        assert!(!prompt.contains("base prompt"));
        assert!(!prompt.contains("Delegated subagent role"));
        assert!(!prompt.contains("depth 2 of 3"));

        let delegate = builtin_profile("delegate");
        let prompt = specialized_system_prompt("base prompt", &delegate);
        assert!(prompt.contains("base prompt\n\n<active_agent name=\"delegate\"/>"));
        assert!(prompt.ends_with(&definition_body(include_str!("../agents/delegate.md"))));
    }

    #[test]
    fn replacement_keeps_declared_project_context_and_working_directory() {
        let base = "base\n\n<project_context>\nproject rules\n</project_context>\n\nCurrent working directory: /repo";
        let reviewer = builtin_profile("reviewer");
        let prompt = specialized_system_prompt(base, &reviewer);
        assert!(!prompt.contains("\n\nbase\n"));
        assert!(prompt.contains("<project_context>\nproject rules\n</project_context>"));
        assert!(prompt.ends_with("Current working directory: /repo"));

        let mut isolated = reviewer;
        isolated.inherit_project_context = false;
        let prompt = specialized_system_prompt(base, &isolated);
        assert!(!prompt.contains("project rules"));
        assert!(prompt.ends_with("Current working directory: /repo"));

        isolated.system_prompt_mode = SystemPromptMode::Append;
        let prompt = specialized_system_prompt(base, &isolated);
        assert!(prompt.contains("base"));
        assert!(!prompt.contains("project rules"));
        assert!(prompt.ends_with("Current working directory: /repo"));
    }

    #[test]
    fn replacement_retains_xml_skills_cwd_and_readonly_memory_without_project_context() {
        let base = "You are a coding assistant.\n\n<tools>\n- read\n</tools>\n\n<project_context>\nproject rules\n</project_context>\n\n<skills>\n<name>review-checklist</name>\n</skills>\n\n<cwd>\n/repo\n</cwd>\n\nInherited memory block.";
        let mut reviewer = builtin_profile("reviewer");
        reviewer.inherit_project_context = false;
        let prompt = specialized_system_prompt(base, &reviewer);
        assert!(!prompt.contains("You are a coding assistant."));
        assert!(!prompt.contains("<tools>"));
        assert!(!prompt.contains("project rules"));
        assert!(prompt.contains("<skills>\n<name>review-checklist</name>\n</skills>"));
        assert!(prompt.contains("<cwd>\n/repo\n</cwd>"));
        assert!(prompt.ends_with("Inherited memory block."));

        let without_context_base =
            "You are a coding assistant.\n\n<tools>\n- read\n</tools>\n\n<cwd>\n/repo\n</cwd>";
        let prompt = specialized_system_prompt(without_context_base, &builtin_profile("scout"));
        assert!(!prompt.contains("You are a coding assistant."));
        assert!(prompt.ends_with("<cwd>\n/repo\n</cwd>"));
    }

    #[test]
    fn nested_profiles_receive_the_upstream_fanout_boundary() {
        let mut profile = builtin_profile("delegate");
        profile.allow_nested_subagents = true;
        let prompt = specialized_system_prompt("base", &profile);
        assert!(prompt.starts_with(
            "You are a child agent with explicit fanout responsibility for this assigned task."
        ));
    }

    #[test]
    fn builtin_capabilities_match_upstream_roles_supported_by_pi_rs() {
        let reviewer = builtin_profile("reviewer");
        assert_eq!(reviewer.tools.unwrap(), ["read", "grep", "find", "ls"]);
        assert_eq!(reviewer.thinking_level, Some(ThinkingLevel::High));
        assert!(!reviewer.allow_nested_subagents);
        assert!(!reviewer.inherit_skills);
        assert_eq!(
            builtin_profile("scout").thinking_level,
            Some(ThinkingLevel::Low)
        );
        assert_eq!(
            builtin_profile("worker").thinking_level,
            Some(ThinkingLevel::High)
        );
        assert_eq!(
            builtin_profile("oracle").thinking_level,
            Some(ThinkingLevel::High)
        );
        assert_eq!(builtin_profile("delegate").thinking_level, None);
        for name in ["worker", "oracle"] {
            assert_eq!(
                builtin_profile(name).default_context,
                IsolatedContextMode::Fork
            );
        }
        for name in ["scout", "reviewer", "delegate"] {
            assert_eq!(
                builtin_profile(name).default_context,
                IsolatedContextMode::Fresh
            );
        }
    }
}
