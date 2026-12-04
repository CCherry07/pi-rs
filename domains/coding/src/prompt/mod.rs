//! Coding system-prompt rendering, project resource discovery, and workspace prompt hooks.

mod render;
pub(crate) mod resources;
mod workspace;

#[cfg(test)]
mod oracle_tests;
#[cfg(test)]
mod tests;

use std::path::PathBuf;
use std::sync::Arc;

use pi_core::WorkspaceSnapshot;
use pi_runtime::{
    PreparedSystemPrompt, PromptContext, PromptOutput, SystemPrompt, SystemPromptFactory,
    SystemPromptRenderer,
};
use pi_utils::path::slash_path;
use serde_json::value::RawValue;

use crate::raw_json::{encode_raw_json, parse_raw_json};

#[cfg(test)]
use render::ContextFile;
use render::build_system_prompt_sections;
pub(crate) use render::{BuildSystemPromptOptions, build_system_prompt};
pub(crate) use resources::{ResourceLoaderOptions, load_resources};
pub(crate) use workspace::WorkspacePromptPlugin;

pub(crate) fn documentation_root() -> PathBuf {
    let source_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../packages/pi");
    let installed = std::env::current_exe().ok().and_then(|executable| {
        executable.parent().and_then(|directory| {
            [
                directory.join("share/pi-rs"),
                directory.join("../share/pi-rs"),
            ]
            .into_iter()
            .find(|path| path.join("README.md").is_file())
        })
    });
    let root = std::env::var_os("PI_DOCUMENTATION_ROOT")
        .map(PathBuf::from)
        .or(installed)
        .unwrap_or(source_root);
    std::fs::canonicalize(&root)
        .unwrap_or_else(|_| pi_utils::path::absolute_from_current_dir(&root))
}

/// Coding product adapter for Pi prompt assembly and project resource discovery.
/// The runtime only sees the prepared renderer and its serialized inspection data.
#[derive(Debug, Clone, Default)]
pub(crate) struct CodingSystemPrompt {
    options: BuildSystemPromptOptions,
    resources: Option<ResourceLoaderOptions>,
}

impl CodingSystemPrompt {
    pub(crate) fn new(options: BuildSystemPromptOptions) -> Self {
        Self {
            options,
            resources: None,
        }
    }

    pub(crate) fn resources(mut self, resources: ResourceLoaderOptions) -> Self {
        self.resources = Some(resources);
        self
    }
}

impl From<CodingSystemPrompt> for SystemPrompt {
    fn from(prompt: CodingSystemPrompt) -> Self {
        Self::dynamic(prompt)
    }
}

impl SystemPromptFactory for CodingSystemPrompt {
    fn prepare(&self, workspace: &WorkspaceSnapshot) -> Result<PreparedSystemPrompt, String> {
        let mut options = self.options.clone();
        options.cwd = workspace.cwd().to_path_buf();
        let documentation = documentation_root();
        options
            .readme_path
            .get_or_insert_with(|| documentation.join("README.md"));
        options
            .docs_path
            .get_or_insert_with(|| documentation.join("docs"));
        options
            .examples_path
            .get_or_insert_with(|| documentation.join("examples"));
        let mut diagnostics = Vec::new();
        let resource_options = if let Some(mut resources) = self.resources.clone() {
            resources.cwd = workspace.cwd().to_path_buf();
            let loaded = load_resources(&resources);
            diagnostics.extend(loaded.diagnostics.clone());
            loaded.apply_to_prompt(&mut options);
            Some(encode_raw_json(&resources)?)
        } else {
            None
        };
        let contributions = options
            .context_files
            .iter()
            .map(|file| pi_core::PromptContribution {
                category: pi_core::ContextCategory::MemoryFiles,
                name: slash_path(&file.path),
                text: format!(
                    "<project_instructions path=\"{}\">\n{}\n</project_instructions>",
                    slash_path(&file.path),
                    file.content
                ),
            })
            .collect();
        let mut prepared = PreparedSystemPrompt::new(CodingPromptRenderer(options));
        prepared.prompt_contributions = contributions;
        prepared.resource_options = resource_options;
        prepared.diagnostics = diagnostics;
        Ok(prepared)
    }
}

struct CodingPromptRenderer(BuildSystemPromptOptions);

impl SystemPromptRenderer for CodingPromptRenderer {
    fn render(&self, context: PromptContext<'_>) -> Result<PromptOutput, String> {
        let mut options = self.0.clone();
        options.cwd = context.workspace.cwd().to_path_buf();
        options.selected_tools = context.selected_tools.to_vec();
        options.hidden_tools = context.hidden_tools.to_vec();
        options.tool_snippets.clear();
        options.tool_guidelines.clear();
        for spec in context.available_tools {
            if let Some(snippet) = &spec.prompt_snippet {
                let snippet = snippet.split_whitespace().collect::<Vec<_>>().join(" ");
                if !snippet.is_empty() {
                    options.tool_snippets.insert(spec.name.clone(), snippet);
                }
            }
            options
                .tool_guidelines
                .insert(spec.name.clone(), spec.prompt_guidelines.clone());
        }
        render_options(options)
    }

    fn render_options(
        &self,
        context: PromptContext<'_>,
        options: &Arc<RawValue>,
    ) -> Result<PromptOutput, String> {
        let mut options: BuildSystemPromptOptions = parse_raw_json(options)?;
        options.hidden_tools = context.hidden_tools.to_vec();
        render_options(options)
    }

    fn render_selected_options(
        &self,
        context: PromptContext<'_>,
        options: &Arc<RawValue>,
    ) -> Result<PromptOutput, String> {
        let mut options: BuildSystemPromptOptions = parse_raw_json(options)?;
        options.selected_tools = context.selected_tools.to_vec();
        options.hidden_tools = context.hidden_tools.to_vec();
        render_options(options)
    }

    fn force_options(&self, options: &Arc<RawValue>, text: &str) -> Option<Arc<RawValue>> {
        let mut options = parse_raw_json::<serde_json::Value>(options).ok()?;
        options.as_object_mut()?.insert(
            "forceSystemPrompt".into(),
            serde_json::Value::String(text.into()),
        );
        encode_raw_json(&options).ok()
    }
}

pub(crate) fn render_options(options: BuildSystemPromptOptions) -> Result<PromptOutput, String> {
    let skills = pi_plugin_skills::render_skill_prompt_options(
        &options.skills,
        &options.selected_tools,
        &options.hidden_tools,
    );
    Ok(PromptOutput {
        system_prompt: build_system_prompt(&options)?,
        sections: if options.force_system_prompt.is_some() {
            None
        } else {
            Some(build_system_prompt_sections(&options)?)
        },
        active_tools: Some(options.selected_tools.clone()),
        forced: options.force_system_prompt.is_some(),
        contributions: skills.contributions,
        options: Some(encode_raw_json(&options)?),
    })
}
