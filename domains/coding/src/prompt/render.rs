//! Pure section-based Coding system-prompt builder.

use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;

use pi_utils::path::slash_path;
use serde::{Deserialize, Serialize};

use super::documentation_root;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ContextFile {
    pub path: PathBuf,
    pub content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct BuildSystemPromptOptions {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub custom_prompt: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub force_system_prompt: Option<String>,
    pub selected_tools: Vec<String>,
    pub hidden_tools: Vec<String>,
    pub tool_snippets: BTreeMap<String, String>,
    pub tool_guidelines: BTreeMap<String, Vec<String>>,
    pub prompt_guidelines: Vec<String>,
    pub append_system_prompt: String,
    #[serde(with = "named_sections")]
    pub sections: Vec<(String, String)>,
    pub cwd: PathBuf,
    pub context_files: Vec<ContextFile>,
    pub skills: Vec<pi::skills::SkillPromptEntry>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub readme_path: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub docs_path: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub examples_path: Option<PathBuf>,
}

impl Default for BuildSystemPromptOptions {
    fn default() -> Self {
        Self {
            custom_prompt: None,
            force_system_prompt: None,
            selected_tools: ["read", "bash", "edit", "write"]
                .into_iter()
                .map(str::to_string)
                .collect(),
            hidden_tools: Vec::new(),
            tool_snippets: BTreeMap::new(),
            tool_guidelines: BTreeMap::new(),
            prompt_guidelines: Vec::new(),
            append_system_prompt: String::new(),
            sections: Vec::new(),
            cwd: PathBuf::new(),
            context_files: Vec::new(),
            skills: Vec::new(),
            readme_path: None,
            docs_path: None,
            examples_path: None,
        }
    }
}

pub(crate) fn build_system_prompt(options: &BuildSystemPromptOptions) -> Result<String, String> {
    if let Some(forced) = &options.force_system_prompt {
        return Ok(forced.clone());
    }
    Ok(build_system_prompt_sections(options)?
        .into_iter()
        .map(|(_, text)| text)
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n"))
}

pub(crate) fn build_system_prompt_sections(
    options: &BuildSystemPromptOptions,
) -> Result<Vec<(String, String)>, String> {
    for (name, _) in &options.sections {
        let mut bytes = name.bytes();
        if name == "preamble"
            || !bytes.next().is_some_and(|byte| byte.is_ascii_lowercase())
            || !bytes.all(|byte| {
                byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_' || byte == b'-'
            })
        {
            return Err(format!("Invalid system prompt section name: {name}"));
        }
    }
    let declared = options
        .selected_tools
        .iter()
        .filter(|name| !options.hidden_tools.contains(name))
        .map(String::as_str)
        .collect::<Vec<_>>();
    let mut sections = Vec::new();
    if let Some(custom) = options
        .custom_prompt
        .as_ref()
        .filter(|text| !text.is_empty())
    {
        sections.push(("preamble".into(), custom.clone()));
    } else {
        sections.push((
            "preamble".into(),
            "You are a coding assistant running inside pi, a coding agent harness. Help users inspect files, run commands, and modify code.".into(),
        ));
        let tools = declared
            .iter()
            .filter_map(|name| {
                options
                    .tool_snippets
                    .get(*name)
                    .filter(|snippet| !snippet.is_empty())
                    .map(|snippet| format!("- {name}: {snippet}"))
            })
            .collect::<Vec<_>>();
        let tools = if tools.is_empty() {
            "(none)".to_string()
        } else {
            tools.join("\n")
        };
        sections.push((
            "tools".into(),
            format!("{tools}\n\nAdditional tools may be available."),
        ));
        sections.push(("rules".into(), build_rules(options, &declared)));
        sections.push(("docs".into(), documentation_prompt(options)));
    }
    if !options.append_system_prompt.is_empty() {
        sections.push(("addendum".into(), options.append_system_prompt.clone()));
    }
    if !options.context_files.is_empty() {
        sections.push((
            "project_context".into(),
            render_project_context(&options.context_files),
        ));
    }
    let skills = pi::skills::render_skill_prompt_options(
        &options.skills,
        &options.selected_tools,
        &options.hidden_tools,
    );
    if !skills.text.is_empty() {
        sections.push(("skills".into(), skills.text));
    }
    sections.push(("cwd".into(), slash_path(&options.cwd)));
    for (name, content) in &options.sections {
        if content.is_empty() {
            continue;
        }
        if let Some((_, value)) = sections.iter_mut().find(|(key, _)| key == name) {
            *value = content.clone();
        } else {
            sections.push((name.clone(), content.clone()));
        }
    }
    Ok(sections
        .into_iter()
        .map(|(name, content)| {
            let content = if name == "preamble" {
                content
            } else {
                format!("<{name}>\n{content}\n</{name}>")
            };
            (name, content)
        })
        .collect())
}

fn build_rules(options: &BuildSystemPromptOptions, selected: &[&str]) -> String {
    let mut guidelines = Vec::new();
    let mut seen = HashSet::new();
    let mut add = |value: &str| {
        let value = value.trim();
        if !value.is_empty() && seen.insert(value.to_string()) {
            guidelines.push(value.to_string());
        }
    };
    let has_bash = selected.contains(&"bash");
    let has_powershell = selected.contains(&"powershell");
    if (has_bash || has_powershell)
        && !selected
            .iter()
            .any(|tool| matches!(*tool, "grep" | "find" | "ls"))
    {
        add(match (has_bash, has_powershell) {
            (true, true) => {
                "Use bash or PowerShell for file operations like listing, searching, and finding files"
            }
            (false, true) => {
                "Use PowerShell for file operations like listing, searching, and finding files"
            }
            _ => "Use bash for file operations like ls, rg, find",
        });
    }
    for name in selected {
        for guideline in options.tool_guidelines.get(*name).into_iter().flatten() {
            add(guideline);
        }
    }
    for guideline in &options.prompt_guidelines {
        add(guideline);
    }
    add("Be concise in your responses");
    add("Show file paths clearly when working with files");
    guidelines
        .into_iter()
        .map(|value| format!("- {value}"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn documentation_prompt(options: &BuildSystemPromptOptions) -> String {
    let root = documentation_root();
    let default_readme = root.join("README.md");
    let default_docs = root.join("docs");
    let default_examples = root.join("examples");
    let readme = options
        .readme_path
        .as_deref()
        .unwrap_or(&default_readme)
        .to_string_lossy();
    let docs = options
        .docs_path
        .as_deref()
        .unwrap_or(&default_docs)
        .to_string_lossy();
    let examples = options
        .examples_path
        .as_deref()
        .unwrap_or(&default_examples)
        .to_string_lossy();
    format!(
        "Pi documentation (read only when the user asks about the harness itself, its SDK, extensions, themes, skills, or TUI):\n- Main documentation: {readme}\n- Additional docs: {docs}\n- Examples: {examples} (extensions, custom tools, SDK)\n- When reading pi docs or examples, resolve docs/... under Additional docs and examples/... under Examples, not the current working directory\n- When asked about: extensions (docs/extensions.md, examples/extensions/), themes (docs/themes.md), skills (docs/skills.md), prompt templates (docs/prompt-templates.md), TUI components (docs/tui.md), keybindings (docs/keybindings.md), SDK integrations (docs/sdk.md), custom providers (docs/custom-provider.md), adding models (docs/models.md), packages (docs/packages.md), environment variables (docs/environment-variables.md), MCP servers (docs/mcp.md), codemode scripts and non-LLM models such as classifiers and image models (docs/codemode.md)\n- Before implementing harness changes, read the relevant docs and examples in full, following related cross-references."
    )
}

fn render_project_context(files: &[ContextFile]) -> String {
    std::iter::once("Project-specific instructions and guidelines:".to_string())
        .chain(files.iter().map(|file| {
            format!(
                "<project_instructions path=\"{}\">\n{}\n</project_instructions>",
                file.path.to_string_lossy(),
                file.content
            )
        }))
        .collect::<Vec<_>>()
        .join("\n\n")
}

mod named_sections {
    use serde::de::{MapAccess, Visitor};
    use serde::ser::SerializeMap;
    use serde::{Deserializer, Serializer};

    pub(super) fn serialize<S: Serializer>(
        sections: &[(String, String)],
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(sections.len()))?;
        for (name, text) in sections {
            map.serialize_entry(name, text)?;
        }
        map.end()
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<(String, String)>, D::Error> {
        struct SectionVisitor;
        impl<'de> Visitor<'de> for SectionVisitor {
            type Value = Vec<(String, String)>;
            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("an object of named system prompt sections")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut sections = Vec::new();
                while let Some(section) = map.next_entry()? {
                    sections.push(section);
                }
                Ok(sections)
            }
        }
        deserializer.deserialize_map(SectionVisitor)
    }
}
