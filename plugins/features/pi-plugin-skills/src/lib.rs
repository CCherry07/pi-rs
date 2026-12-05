#![forbid(unsafe_code)]

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use pi_core::PluginId;
use pi_plugin::{
    AgentPluginContext, BeforeAgentStartEvent, BeforeAgentStartPatch, Command, CommandContext,
    CommandError, CommandOutcome, CommandSpec, Plugin, PluginError, RegisterContext,
};
use pi_utils::{
    frontmatter::{FrontmatterStatus, parse_frontmatter},
    path::{absolute_from_current_dir as absolute, slash_path},
    text::escape_xml,
};
use serde::{Deserialize, Serialize};

pub mod management;

const CONFIG_DIR_NAME: &str = ".pi";
const AGENTS_DIR_NAME: &str = ".agents";
const HERMES_DIR_NAME: &str = ".hermes";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillLoaderOptions {
    pub cwd: PathBuf,
    pub agent_dir: PathBuf,
    pub additional_paths: Vec<PathBuf>,
    /// Includes project roots, agent-dir skills, and the user `~/.agents/skills` root.
    pub include_defaults: bool,
    pub enable_commands: bool,
    #[serde(default = "default_project_trusted")]
    pub project_trusted: bool,
}

fn default_project_trusted() -> bool {
    true
}

impl SkillLoaderOptions {
    pub fn new(cwd: impl Into<PathBuf>, agent_dir: impl Into<PathBuf>) -> Self {
        Self {
            cwd: cwd.into(),
            agent_dir: agent_dir.into(),
            additional_paths: Vec::new(),
            include_defaults: true,
            enable_commands: true,
            project_trusted: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillInfo {
    pub name: String,
    pub description: String,
    pub file_path: PathBuf,
    pub content: String,
    pub disable_model_invocation: bool,
}

impl SkillInfo {
    /// Constructs a pure in-memory skill with no filesystem path.
    /// Inline skills are injected directly into `<skills>` in the system prompt
    /// without requiring local `read` or `bash` filesystem tools.
    pub fn inline(
        name: impl Into<String>,
        description: impl Into<String>,
        content: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            file_path: PathBuf::new(),
            content: content.into(),
            disable_model_invocation: false,
        }
    }

    pub fn with_disable_model_invocation(mut self, disable: bool) -> Self {
        self.disable_model_invocation = disable;
        self
    }

    pub fn is_inline(&self) -> bool {
        self.file_path.as_os_str().is_empty()
    }
}

/// Model-facing metadata shared with the Coding prompt's mutable options.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillPromptEntry {
    pub name: String,
    pub description: String,
    pub file_path: PathBuf,
    #[serde(default)]
    pub base_dir: PathBuf,
    #[serde(default)]
    pub source_info: serde_json::Value,
    #[serde(default)]
    pub disable_model_invocation: bool,
}

impl From<&SkillInfo> for SkillPromptEntry {
    fn from(skill: &SkillInfo) -> Self {
        Self {
            name: skill.name.clone(),
            description: skill.description.clone(),
            file_path: skill.file_path.clone(),
            base_dir: skill
                .file_path
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .to_path_buf(),
            source_info: serde_json::to_value(skill_source_info(skill))
                .unwrap_or(serde_json::Value::Null),
            disable_model_invocation: skill.disable_model_invocation,
        }
    }
}

#[derive(Default)]
pub struct SkillPromptText {
    pub text: String,
    pub contributions: Vec<pi_core::PromptContribution>,
}

/// The plugin owns catalog formatting even when a product renderer composes
/// its section from options edited by another extension.
pub fn render_skill_prompt_options(
    skills: &[SkillPromptEntry],
    selected: &[String],
    hidden: &[String],
) -> SkillPromptText {
    let Some(reader) = SkillFileReadTool::from_selection(selected, hidden) else {
        return SkillPromptText::default();
    };
    let skills = skills
        .iter()
        .map(|skill| SkillInfo {
            name: skill.name.clone(),
            description: skill.description.clone(),
            file_path: skill.file_path.clone(),
            content: String::new(),
            disable_model_invocation: skill.disable_model_invocation,
        })
        .collect::<Vec<_>>();
    let rendered = format_skills_for_prompt(&skills, reader);
    SkillPromptText {
        text: rendered.prompt.trim().to_string(),
        contributions: rendered.contributions,
    }
}

/// Observes successful explicit skill expansion. Catalog advertisement alone
/// is not usage. Observers must be best effort and must not change the catalog.
pub trait SkillActivityObserver: Send + Sync {
    fn used(&self, skill: &SkillInfo);
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillDiagnosticKind {
    Warning,
    Collision,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillDiagnostic {
    pub kind: SkillDiagnosticKind,
    pub message: String,
    pub path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillSourceInput<T> {
    pub path: PathBuf,
    pub source: T,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourcedSkill<T> {
    pub skill: SkillInfo,
    pub source: T,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourcedSkillDiagnostic<T> {
    pub kind: SkillDiagnosticKind,
    pub message: String,
    pub path: PathBuf,
    pub source: T,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourcedSkillCatalog<T> {
    pub skills: Vec<SourcedSkill<T>>,
    pub diagnostics: Vec<SourcedSkillDiagnostic<T>>,
}

/// Immutable generation-local skill discovery result.
///
/// The catalog owns discovery and selection so callers never need to repeat
/// collision, private-path, or model-visibility policy.
#[derive(Debug, Clone)]
pub struct SkillCatalog {
    skills: Arc<Vec<SkillInfo>>,
    diagnostics: Arc<Vec<SkillDiagnostic>>,
    command_sources: Arc<HashMap<PathBuf, pi_plugin::CommandSourceInfo>>,
}

/// Per-run projection requested from a [`SkillCatalog`].
///
/// Additional paths are invocation-private candidates. They do not enter the
/// reusable catalog, and their skills are available only when explicitly named.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SkillPromptSelection {
    pub inherit: bool,
    pub names: Vec<String>,
    pub additional_paths: Vec<PathBuf>,
}

/// Skills and non-fatal diagnostics selected for one model prompt.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SkillPromptProjection {
    skills: Vec<SkillInfo>,
    warnings: Vec<String>,
}

impl SkillPromptProjection {
    pub fn skills(&self) -> &[SkillInfo] {
        &self.skills
    }

    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }
}

/// Adapter seam for selecting a prompt-local view of the immutable skill catalog.
///
/// Normal Pi sessions use the complete catalog. Features that launch a
/// specialized run can provide a projector without changing skill discovery or
/// teaching the generic session runtime about skills.
pub trait SkillPromptProjector: Send + Sync {
    fn project(
        &self,
        context: &AgentPluginContext,
        event: &BeforeAgentStartEvent,
        catalog: &SkillCatalog,
    ) -> SkillPromptProjection;
}

impl SkillCatalog {
    pub fn load(options: &SkillLoaderOptions) -> Self {
        let cwd = absolute(&options.cwd);
        let agent_dir = absolute(&options.agent_dir);
        let roots = skill_roots(
            &cwd,
            &agent_dir,
            &options.additional_paths,
            options.include_defaults,
            options.project_trusted,
        );
        let (skills, diagnostics) = load_skill_roots_slice(&roots);
        let user_roots = [
            Some(agent_dir.join("skills")),
            std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".agents/skills")),
        ];
        let additional_abs = options
            .additional_paths
            .iter()
            .map(|path| absolute(&cwd.join(path)))
            .collect::<HashSet<_>>();
        let root_entries = roots
            .iter()
            .map(|root| {
                let scope = if user_roots.iter().flatten().any(|user| user == root) {
                    pi_plugin::CommandSourceScope::User
                } else if root.starts_with(&cwd) && !additional_abs.contains(root) {
                    pi_plugin::CommandSourceScope::Project
                } else {
                    pi_plugin::CommandSourceScope::Temporary
                };
                let base_dir = if root.is_file() {
                    root.parent().unwrap_or(root)
                } else {
                    root
                }
                .to_string_lossy()
                .into_owned();
                (root.as_path(), scope, base_dir)
            })
            .collect::<Vec<_>>();
        let command_sources = skills
            .iter()
            .map(|skill| {
                let matched = root_entries
                    .iter()
                    .find(|(root, _, _)| skill.file_path.starts_with(root));
                let mut info = skill_source_info(skill);
                info.scope = matched
                    .map_or(pi_plugin::CommandSourceScope::Temporary, |(_, scope, _)| {
                        *scope
                    });
                info.base_dir = matched.map(|(_, _, base_dir)| base_dir.clone());
                (skill.file_path.clone(), info)
            })
            .collect();
        Self {
            skills: Arc::new(skills),
            diagnostics: Arc::new(diagnostics),
            command_sources: Arc::new(command_sources),
        }
    }

    pub fn from_skills(skills: impl IntoIterator<Item = SkillInfo>) -> Self {
        Self {
            skills: Arc::new(skills.into_iter().collect()),
            diagnostics: Arc::new(Vec::new()),
            command_sources: Arc::new(HashMap::new()),
        }
    }

    pub fn skills(&self) -> &[SkillInfo] {
        &self.skills
    }

    pub fn diagnostics(&self) -> &[SkillDiagnostic] {
        &self.diagnostics
    }

    pub fn all_for_prompt(&self) -> SkillPromptProjection {
        SkillPromptProjection {
            skills: self.skills.as_ref().clone(),
            warnings: Vec::new(),
        }
    }

    /// Resolves one prompt-local projection. Explicit agent-local candidates
    /// take precedence over inherited skills with the same name.
    pub fn project(&self, selection: &SkillPromptSelection) -> SkillPromptProjection {
        let (local_skills, local_diagnostics) =
            load_skill_roots(selection.additional_paths.iter().cloned());
        let local_by_name = local_skills
            .iter()
            .map(|skill| (skill.name.as_str(), skill))
            .collect::<HashMap<_, _>>();
        let inherited_by_name = self
            .skills
            .iter()
            .map(|skill| (skill.name.as_str(), skill))
            .collect::<HashMap<_, _>>();

        let mut warnings = local_diagnostics
            .into_iter()
            .map(|diagnostic| {
                format!(
                    "agent-local skill diagnostic at {}: {}",
                    diagnostic.path.display(),
                    diagnostic.message
                )
            })
            .collect::<Vec<_>>();
        let mut selected = Vec::new();
        let mut seen = HashSet::new();
        for name in &selection.names {
            if !seen.insert(name.as_str()) {
                continue;
            }
            match local_by_name
                .get(name.as_str())
                .copied()
                .or_else(|| inherited_by_name.get(name.as_str()).copied())
            {
                Some(skill) => selected.push(skill.clone()),
                None => warnings.push(format!(
                    "configured skill {name:?} was not found in agent-local skillPath entries or the inherited skill catalog"
                )),
            }
        }

        let mut skills = if selection.inherit {
            self.skills.as_ref().clone()
        } else {
            Vec::new()
        };
        for skill in selected {
            if let Some(index) = skills
                .iter()
                .position(|candidate| candidate.name == skill.name)
            {
                skills[index] = skill;
            } else {
                skills.push(skill);
            }
        }
        SkillPromptProjection { skills, warnings }
    }
}

/// A generation-local, immutable catalog of skills.
///
/// Construct this plugin through `PiRuntimeBuilder::plugin_factory` so every
/// runtime reload rescans the configured roots and publishes a new catalog as
/// part of the next runtime generation.
pub struct SkillsPlugin {
    catalog: SkillCatalog,
    enable_commands: bool,
    prompt_projector: Option<Arc<dyn SkillPromptProjector>>,
    activity_observer: Option<Arc<dyn SkillActivityObserver>>,
}

impl SkillsPlugin {
    pub fn new(options: SkillLoaderOptions) -> Self {
        Self::load(options)
    }

    pub fn load(options: SkillLoaderOptions) -> Self {
        let enable_commands = options.enable_commands;
        Self {
            catalog: SkillCatalog::load(&options),
            enable_commands,
            prompt_projector: None,
            activity_observer: None,
        }
    }

    pub fn load_with_prompt_projector(
        options: SkillLoaderOptions,
        prompt_projector: Arc<dyn SkillPromptProjector>,
    ) -> Self {
        let mut plugin = Self::load(options);
        plugin.prompt_projector = Some(prompt_projector);
        plugin
    }

    pub fn from_skills(skills: impl IntoIterator<Item = SkillInfo>) -> Self {
        Self {
            catalog: SkillCatalog::from_skills(skills),
            enable_commands: true,
            prompt_projector: None,
            activity_observer: None,
        }
    }

    pub fn with_commands(mut self, enable_commands: bool) -> Self {
        self.enable_commands = enable_commands;
        self
    }

    pub fn with_prompt_projector(
        mut self,
        prompt_projector: Arc<dyn SkillPromptProjector>,
    ) -> Self {
        self.prompt_projector = Some(prompt_projector);
        self
    }

    pub fn skills(&self) -> &[SkillInfo] {
        self.catalog.skills()
    }

    pub fn with_activity_observer(
        mut self,
        observer: Option<Arc<dyn SkillActivityObserver>>,
    ) -> Self {
        self.activity_observer = observer;
        self
    }

    pub fn diagnostics(&self) -> &[SkillDiagnostic] {
        self.catalog.diagnostics()
    }
}

/// Loads source-tagged roots while preserving each caller-owned source value
/// exactly on both skills and diagnostics.
pub fn load_sourced_skills<T: Clone>(
    inputs: impl IntoIterator<Item = SkillSourceInput<T>>,
) -> SourcedSkillCatalog<T> {
    let mut sourced = SourcedSkillCatalog {
        skills: Vec::new(),
        diagnostics: Vec::new(),
    };
    for input in inputs {
        let mut skills = Vec::new();
        let mut diagnostics = Vec::new();
        let mut names = HashMap::new();
        let mut real_paths = HashSet::new();
        collect_skill_root(
            &absolute(&input.path),
            &mut skills,
            &mut diagnostics,
            &mut names,
            &mut real_paths,
        );
        sourced
            .skills
            .extend(skills.into_iter().map(|skill| SourcedSkill {
                skill,
                source: input.source.clone(),
            }));
        sourced
            .diagnostics
            .extend(
                diagnostics
                    .into_iter()
                    .map(|diagnostic| SourcedSkillDiagnostic {
                        kind: diagnostic.kind,
                        message: diagnostic.message,
                        path: diagnostic.path,
                        source: input.source.clone(),
                    }),
            );
    }
    sourced
}

struct SkillCommand {
    skill: SkillInfo,
    activity_observer: Option<Arc<dyn SkillActivityObserver>>,
    source_info: pi_plugin::CommandSourceInfo,
}

fn skill_source_info(skill: &SkillInfo) -> pi_plugin::CommandSourceInfo {
    if skill.is_inline() {
        return pi_plugin::CommandSourceInfo {
            path: String::new(),
            source: "inline".to_string(),
            scope: pi_plugin::CommandSourceScope::Temporary,
            origin: pi_plugin::CommandSourceOrigin::TopLevel,
            base_dir: None,
            changelog_path: None,
        };
    }
    pi_plugin::CommandSourceInfo {
        path: skill.file_path.to_string_lossy().into_owned(),
        source: "local".to_string(),
        scope: pi_plugin::CommandSourceScope::Temporary,
        origin: pi_plugin::CommandSourceOrigin::TopLevel,
        base_dir: skill
            .file_path
            .parent()
            .map(|path| path.to_string_lossy().into_owned()),
        changelog_path: None,
    }
}

#[async_trait]
impl Command for SkillCommand {
    fn metadata(&self) -> Option<pi_plugin::CommandMetadata> {
        Some(pi_plugin::CommandMetadata {
            source: pi_plugin::CommandSource::Skill,
            source_info: self.source_info.clone(),
        })
    }
    fn spec(&self) -> CommandSpec {
        CommandSpec {
            name: format!("skill:{}", self.skill.name),
            description: self.skill.description.clone(),
            argument_hint: Some("[task]".to_string()),
        }
    }

    async fn execute(
        &self,
        context: CommandContext,
        arguments: String,
    ) -> Result<CommandOutcome, CommandError> {
        if context.signal().is_aborted() {
            return Err(CommandError::Aborted);
        }
        if let Some(observer) = &self.activity_observer {
            observer.used(&self.skill);
        }
        Ok(CommandOutcome::TransformInput(render_skill_invocation(
            &self.skill,
            &arguments,
        )))
    }
}

fn render_skill_invocation(skill: &SkillInfo, arguments: &str) -> String {
    let block = if skill.is_inline() {
        format!(
            "<skill name=\"{}\">\n{}\n</skill>",
            escape_xml(&skill.name),
            skill.content
        )
    } else {
        let base_dir = skill
            .file_path
            .parent()
            .unwrap_or_else(|| std::path::Path::new("."));
        format!(
            "<skill name=\"{}\" location=\"{}\">\nReferences are relative to {}.\n\n{}\n</skill>",
            skill.name,
            slash_path(&skill.file_path),
            slash_path(base_dir),
            skill.content
        )
    };
    if arguments.is_empty() {
        block
    } else {
        format!("{block}\n\n{arguments}")
    }
}

#[pi_plugin::plugin]
impl Plugin for SkillsPlugin {
    fn id(&self) -> PluginId {
        PluginId::new("skills")
    }

    fn register(&self, context: &mut RegisterContext<'_>) -> pi_plugin::Result<()> {
        if !self.enable_commands {
            return Ok(());
        }
        for skill in self.catalog.skills() {
            context.register_command(Arc::new(SkillCommand {
                skill: skill.clone(),
                activity_observer: self.activity_observer.clone(),
                source_info: self
                    .catalog
                    .command_sources
                    .get(&skill.file_path)
                    .cloned()
                    .unwrap_or_else(|| skill_source_info(skill)),
            }))?;
        }
        Ok(())
    }

    async fn before_agent_start(
        &self,
        context: AgentPluginContext,
        event: BeforeAgentStartEvent,
    ) -> Result<BeforeAgentStartPatch, PluginError> {
        let projection = self.prompt_projector.as_ref().map_or_else(
            || self.catalog.all_for_prompt(),
            |projector| projector.project(&context, &event, &self.catalog),
        );
        if let Some(state) = &event.prompt_state {
            let mut deserializer = serde_json::Deserializer::from_str(state.options().get());
            deserializer.disable_recursion_limit();
            let mut options =
                serde_json::Value::deserialize(serde_stacker::Deserializer::new(&mut deserializer))
                    .map_err(|error| PluginError::Failure(error.to_string()))?;
            deserializer
                .end()
                .map_err(|error| PluginError::Failure(error.to_string()))?;
            if options.get("skills").is_some() {
                let entries = projection
                    .skills()
                    .iter()
                    .map(|skill| {
                        let mut entry = SkillPromptEntry::from(skill);
                        if let Some(source) = self.catalog.command_sources.get(&skill.file_path) {
                            entry.source_info =
                                serde_json::to_value(source).unwrap_or(serde_json::Value::Null);
                        }
                        entry
                    })
                    .collect::<Vec<_>>();
                options["skills"] = serde_json::to_value(entries)
                    .map_err(|error| PluginError::Failure(error.to_string()))?;
                let options = Arc::from(
                    serde_json::value::to_raw_value(&options)
                        .map_err(|error| PluginError::Failure(error.to_string()))?,
                );
                return Ok(BeforeAgentStartPatch {
                    prompt_state: Some(state.with_options(options).map_err(PluginError::Failure)?),
                    ..Default::default()
                });
            }
        }
        let hidden = event
            .prompt_state
            .as_ref()
            .map_or(&[][..], |state| state.hidden_tools());
        let file_skills = projection
            .skills()
            .iter()
            .filter(|skill| !skill.is_inline())
            .cloned()
            .collect::<Vec<_>>();
        let inline_skills = projection
            .skills()
            .iter()
            .filter(|skill| skill.is_inline() && !skill.disable_model_invocation)
            .collect::<Vec<_>>();

        let mut prompt_suffix = String::new();
        let mut contributions = Vec::new();
        if !file_skills.is_empty()
            && let Some(reader) = SkillFileReadTool::from_selection(&event.active_tools, hidden)
        {
            let catalog = format_skills_for_prompt(&file_skills, reader);
            prompt_suffix.push_str(&catalog.prompt);
            contributions.extend(catalog.contributions);
        }
        if !inline_skills.is_empty() {
            prompt_suffix.push_str("\n\n<skills>\n");
            for skill in inline_skills {
                let entry = format!(
                    "  <skill name=\"{}\" description=\"{}\">\n{}\n  </skill>\n",
                    escape_xml(&skill.name),
                    escape_xml(&skill.description),
                    skill.content
                );
                prompt_suffix.push_str(&entry);
                contributions.push(pi_core::PromptContribution {
                    category: pi_core::ContextCategory::Skills,
                    name: skill.name.clone(),
                    text: entry,
                });
            }
            prompt_suffix.push_str("</skills>");
        }
        if prompt_suffix.is_empty() {
            return Ok(BeforeAgentStartPatch::default());
        }
        Ok(BeforeAgentStartPatch {
            prompt_contributions: contributions,
            system_prompt: Some(format!("{}{prompt_suffix}", event.system_prompt)),
            messages: Vec::new(),
            prompt_state: None,
        })
    }
}

fn skill_roots(
    cwd: &Path,
    agent_dir: &Path,
    extra: &[PathBuf],
    defaults: bool,
    project_trusted: bool,
) -> Vec<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    skill_roots_with_home(
        cwd,
        agent_dir,
        extra,
        defaults,
        project_trusted,
        home.as_deref(),
    )
}

fn skill_roots_with_home(
    cwd: &Path,
    agent_dir: &Path,
    extra: &[PathBuf],
    defaults: bool,
    project_trusted: bool,
    home: Option<&Path>,
) -> Vec<PathBuf> {
    let user_skills = home.map(|home| home.join(AGENTS_DIR_NAME).join("skills"));
    let mut roots = Vec::new();
    if defaults {
        if project_trusted {
            roots.push(cwd.join(CONFIG_DIR_NAME).join("skills"));
            if let Some(root) = project_root(cwd) {
                roots.push(root.join(HERMES_DIR_NAME).join("skills"));
            }
            roots.extend(ancestor_agent_skill_dirs(cwd, user_skills.as_deref()));
        }
        roots.push(agent_dir.join("skills"));
    }
    roots.extend(extra.iter().map(|path| {
        if path.is_absolute() {
            path.clone()
        } else {
            cwd.join(path)
        }
    }));
    // Keep the product's first-root-wins precedence: explicit and managed roots
    // precede the user cross-tool default, which is independent of project trust.
    if defaults {
        roots.extend(user_skills.map(|path| cwd.join(path)));
    }

    roots
}

fn load_skill_roots(
    roots: impl IntoIterator<Item = PathBuf>,
) -> (Vec<SkillInfo>, Vec<SkillDiagnostic>) {
    let roots = roots.into_iter().collect::<Vec<_>>();
    load_skill_roots_slice(&roots)
}

fn load_skill_roots_slice(roots: &[PathBuf]) -> (Vec<SkillInfo>, Vec<SkillDiagnostic>) {
    let mut skills = Vec::new();
    let mut diagnostics = Vec::new();
    let mut names = HashMap::<String, PathBuf>::new();
    let mut real_paths = HashSet::new();
    for root in roots {
        collect_skill_root(
            root,
            &mut skills,
            &mut diagnostics,
            &mut names,
            &mut real_paths,
        );
    }
    (skills, diagnostics)
}

const PARALLEL_SKILL_LOAD_MIN_FILES: usize = 16;
const MAX_SKILL_LOAD_WORKERS: usize = 8;

fn collect_skill_root(
    root: &Path,
    skills: &mut Vec<SkillInfo>,
    diagnostics: &mut Vec<SkillDiagnostic>,
    names: &mut HashMap<String, PathBuf>,
    real_paths: &mut HashSet<PathBuf>,
) {
    let candidates = if root.is_file() {
        let canonical = std::fs::canonicalize(root).unwrap_or_else(|_| absolute(root));
        if !real_paths.insert(canonical) {
            return;
        }
        let declared = root.file_name().is_some_and(|name| name == "SKILL.md");
        vec![(root.to_path_buf(), declared)]
    } else {
        discover_skill_files(root, true)
            .into_iter()
            .filter_map(|candidate| {
                real_paths
                    .insert(candidate.canonical_path)
                    .then_some((candidate.path, candidate.declared))
            })
            .collect::<Vec<_>>()
    };

    if candidates.is_empty() {
        return;
    }

    let loaded = load_skill_candidates(&candidates);
    for (result, (file, _)) in loaded.into_iter().zip(candidates) {
        match result {
            Ok(Some(skill)) => {
                if let Some(winner) = names.get(&skill.name) {
                    diagnostics.push(SkillDiagnostic {
                        kind: SkillDiagnosticKind::Collision,
                        message: format!(
                            "name {:?} collision; winner: {}",
                            skill.name,
                            winner.display()
                        ),
                        path: file,
                    });
                } else {
                    names.insert(skill.name.clone(), file);
                    skills.push(skill);
                }
            }
            Ok(None) => {}
            Err(message) => diagnostics.push(SkillDiagnostic {
                kind: SkillDiagnosticKind::Warning,
                message,
                path: file,
            }),
        }
    }
}

fn load_skill_candidates(candidates: &[(PathBuf, bool)]) -> Vec<Result<Option<SkillInfo>, String>> {
    if candidates.len() < PARALLEL_SKILL_LOAD_MIN_FILES {
        return candidates
            .iter()
            .map(|(path, declared)| load_skill(path, *declared))
            .collect();
    }
    let workers = std::thread::available_parallelism()
        .map_or(1, usize::from)
        .clamp(1, MAX_SKILL_LOAD_WORKERS)
        .min(candidates.len());
    if workers <= 1 {
        return candidates
            .iter()
            .map(|(path, declared)| load_skill(path, *declared))
            .collect();
    }
    let chunk_size = candidates.len().div_ceil(workers);
    std::thread::scope(|scope| {
        let mut chunks = candidates.chunks(chunk_size);
        let first = chunks.next().expect("nonempty skill candidates");
        let handles = chunks
            .map(|chunk| {
                scope.spawn(move || {
                    chunk
                        .iter()
                        .map(|(path, declared)| load_skill(path, *declared))
                        .collect::<Vec<_>>()
                })
            })
            .collect::<Vec<_>>();
        let mut results = Vec::with_capacity(candidates.len());
        results.extend(
            first
                .iter()
                .map(|(path, declared)| load_skill(path, *declared)),
        );
        for handle in handles {
            results.extend(handle.join().expect("skill loader worker panicked"));
        }
        results
    })
}

fn ancestor_agent_skill_dirs(cwd: &Path, user_skills: Option<&Path>) -> Vec<PathBuf> {
    let git_root = project_root(cwd);
    let user_skills = user_skills.map(absolute);
    let mut roots = Vec::new();
    for ancestor in cwd.ancestors() {
        let skills = ancestor.join(AGENTS_DIR_NAME).join("skills");
        if user_skills
            .as_ref()
            .is_none_or(|user_skills| absolute(&skills) != *user_skills)
        {
            roots.push(skills);
        }
        if git_root == Some(ancestor) {
            break;
        }
    }
    roots
}

fn project_root(cwd: &Path) -> Option<&Path> {
    cwd.ancestors()
        .find(|ancestor| ancestor.join(".git").exists())
}

struct DiscoveredSkillFile {
    path: PathBuf,
    canonical_path: PathBuf,
    declared: bool,
}

fn discover_skill_files(root: &Path, include_root_md: bool) -> Vec<DiscoveredSkillFile> {
    if !root.is_dir() {
        return Vec::new();
    }
    let canonical_root = std::fs::canonicalize(root).unwrap_or_else(|_| absolute(root));
    let mut visited = HashSet::new();
    if !visited.insert(canonical_root.clone()) {
        return Vec::new();
    }
    let mut files = Vec::new();
    discover_skill_files_inner(
        root,
        &canonical_root,
        include_root_md,
        &mut visited,
        &mut files,
    );
    files
}

fn discover_skill_files_inner(
    root: &Path,
    canonical_root: &Path,
    include_root_md: bool,
    visited: &mut HashSet<PathBuf>,
    out: &mut Vec<DiscoveredSkillFile>,
) {
    let declared = root.join("SKILL.md");
    if let Ok(meta) = std::fs::symlink_metadata(&declared) {
        let file_type = meta.file_type();
        if file_type.is_file() {
            out.push(DiscoveredSkillFile {
                path: declared,
                canonical_path: canonical_root.join("SKILL.md"),
                declared: true,
            });
            return;
        }
        if file_type.is_symlink() && declared.is_file() {
            let canonical_path =
                std::fs::canonicalize(&declared).unwrap_or_else(|_| absolute(&declared));
            out.push(DiscoveredSkillFile {
                path: declared,
                canonical_path,
                declared: true,
            });
            return;
        }
    }
    let mut entries = std::fs::read_dir(root)
        .ok()
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .collect::<Vec<_>>();
    entries.sort_by_key(std::fs::DirEntry::file_name);
    for entry in entries {
        let file_name = entry.file_name();
        let name = file_name.to_string_lossy();
        if name.starts_with('.') || name == "node_modules" {
            continue;
        }
        let path = entry.path();
        match entry.file_type().ok() {
            Some(ft) if ft.is_dir() => {
                let child_canonical = canonical_root.join(&file_name);
                if visited.insert(child_canonical.clone()) {
                    discover_skill_files_inner(&path, &child_canonical, false, visited, out);
                }
            }
            Some(ft) if ft.is_file() => {
                if include_root_md && path.extension().is_some_and(|ext| ext == "md") {
                    out.push(DiscoveredSkillFile {
                        path,
                        canonical_path: canonical_root.join(&file_name),
                        declared: false,
                    });
                }
            }
            _ => {
                if path.is_dir() {
                    let child_canonical =
                        std::fs::canonicalize(&path).unwrap_or_else(|_| absolute(&path));
                    if visited.insert(child_canonical.clone()) {
                        discover_skill_files_inner(&path, &child_canonical, false, visited, out);
                    }
                } else if include_root_md
                    && path.is_file()
                    && path.extension().is_some_and(|ext| ext == "md")
                {
                    let canonical_path =
                        std::fs::canonicalize(&path).unwrap_or_else(|_| absolute(&path));
                    out.push(DiscoveredSkillFile {
                        path,
                        canonical_path,
                        declared: false,
                    });
                }
            }
        }
    }
}

#[derive(Deserialize, Default)]
struct Frontmatter {
    name: Option<String>,
    description: Option<String>,
    #[serde(rename = "disable-model-invocation")]
    disable_model_invocation: Option<bool>,
}

fn load_skill(path: &Path, declared: bool) -> Result<Option<SkillInfo>, String> {
    let content = std::fs::read_to_string(path).map_err(|error| error.to_string())?;
    parse_skill_document(path, &content, declared)
}

fn parse_skill_document(
    path: &Path,
    content: &str,
    declared: bool,
) -> Result<Option<SkillInfo>, String> {
    let document = match parse_frontmatter::<Frontmatter>(content) {
        Ok(document) if document.status != FrontmatterStatus::Unterminated => document,
        Ok(_) if !declared => return Ok(None),
        Ok(_) => return Err("unterminated frontmatter".to_string()),
        Err(_) if !declared => return Ok(None),
        Err(error) => return Err(error.to_string()),
    };
    let frontmatter = document.frontmatter.unwrap_or_default();
    let description = match frontmatter
        .description
        .filter(|value| !value.trim().is_empty())
    {
        Some(description) => description,
        None if !declared => return Ok(None),
        None => return Err("description is required".to_string()),
    };
    if description.len() > 1024 {
        return Err("description exceeds 1024 characters".to_string());
    }
    let parent_name = path
        .parent()
        .and_then(Path::file_name)
        .and_then(|value| value.to_str())
        .unwrap_or("skill");
    let name = frontmatter.name.unwrap_or_else(|| parent_name.to_string());
    Ok(Some(SkillInfo {
        name,
        description,
        file_path: absolute(path),
        content: document.body.trim().to_string(),
        disable_model_invocation: frontmatter.disable_model_invocation.unwrap_or(false),
    }))
}

#[derive(Default)]
struct FormattedSkillPrompt {
    prompt: String,
    contributions: Vec<pi_core::PromptContribution>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SkillFileReadTool {
    Read,
    Bash,
    Indirect,
}

impl SkillFileReadTool {
    fn from_selection(selected: &[String], hidden: &[String]) -> Option<Self> {
        let selected = |name| selected.iter().any(|tool| tool == name);
        let hidden = |name| hidden.iter().any(|tool| tool == name);
        if selected("read") && !hidden("read") {
            Some(Self::Read)
        } else if selected("bash") && !hidden("bash") {
            Some(Self::Bash)
        } else if selected("read") || selected("bash") {
            Some(Self::Indirect)
        } else {
            None
        }
    }

    fn instruction(self) -> &'static str {
        match self {
            Self::Read => {
                "Use the read tool to load a skill's file when the task matches its description."
            }
            Self::Bash => "Use bash to load a skill's file when the task matches its description.",
            Self::Indirect => "Load a skill's file when the task matches its description.",
        }
    }
}

fn format_skills_for_prompt(
    skills: &[SkillInfo],
    reader: SkillFileReadTool,
) -> FormattedSkillPrompt {
    let visible = skills
        .iter()
        .filter(|skill| !skill.disable_model_invocation)
        .collect::<Vec<_>>();
    if visible.is_empty() {
        return FormattedSkillPrompt::default();
    }
    let mut prompt = format!(
        "\n\nThe following skills provide specialized instructions for specific tasks.\n{}\nResolve relative paths against the skill's directory (parent of SKILL.md). Use absolute paths in tool calls.\n\n<available_skills>\n",
        reader.instruction(),
    );
    let mut contributions = Vec::with_capacity(visible.len());
    for skill in visible {
        let entry = format!(
            "  <skill>\n    <name>{}</name>\n    <description>{}</description>\n    <location>{}</location>\n  </skill>\n",
            escape_xml(&skill.name),
            escape_xml(&skill.description),
            escape_xml(&slash_path(&skill.file_path))
        );
        prompt.push_str(&entry);
        contributions.push(pi_core::PromptContribution {
            category: pi_core::ContextCategory::Skills,
            name: skill.name.clone(),
            text: entry,
        });
    }
    prompt.push_str("</available_skills>");
    // Shared catalog instructions and delimiters remain in System prompt.
    // Skill rows measure only the advertised name, description and location.
    FormattedSkillPrompt {
        prompt,
        contributions,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pi_core::{AbortHandle, ModelId, ProviderId, RunId};
    use pi_runtime::PiRuntime;
    use pi_test_support::ScriptedProviderPlugin;

    #[test]
    fn skill_documents_share_bom_and_crlf_frontmatter_handling() {
        let skill = parse_skill_document(
            Path::new("/skills/demo/SKILL.md"),
            "\u{feff}---\r\nname: demo\r\ndescription: Demo skill\r\n---\r\n\r\nUse it.\r\n",
            true,
        )
        .unwrap()
        .unwrap();
        assert_eq!(skill.name, "demo");
        assert_eq!(skill.description, "Demo skill");
        assert_eq!(skill.content, "Use it.");
    }

    #[tokio::test]
    async fn command_registry_expands_explicit_skill_invocation() {
        #[derive(Default)]
        struct Observer(std::sync::Mutex<Vec<PathBuf>>);
        impl SkillActivityObserver for Observer {
            fn used(&self, skill: &SkillInfo) {
                self.0.lock().unwrap().push(skill.file_path.clone());
            }
        }
        let observer = Arc::new(Observer::default());
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("SKILL.md");
        std::fs::write(
            &path,
            "---\nname: grill-me\ndescription: Interview the user\ndisable-model-invocation: true\n---\n\n# Instructions\nAsk questions.",
        )
        .unwrap();
        let runtime = PiRuntime::builder()
            .plugin(
                SkillsPlugin::from_skills([SkillInfo {
                    name: "grill-me".to_string(),
                    description: "Interview the user".to_string(),
                    file_path: path.clone(),
                    content: "# Instructions\nAsk questions.".to_string(),
                    disable_model_invocation: true,
                }])
                .with_activity_observer(Some(observer.clone())),
            )
            .build()
            .unwrap();
        let outcome = runtime
            .execute_command("/skill:grill-me sharpen this design")
            .await
            .unwrap()
            .expect("skill command should be registered");
        let CommandOutcome::TransformInput(text) = outcome else {
            panic!("expected transformed input")
        };
        assert!(text.contains("<skill name=\"grill-me\""));
        assert!(!text.contains("disable-model-invocation"));
        assert!(text.ends_with("sharpen this design"));
        assert_eq!(*observer.0.lock().unwrap(), [path]);
    }

    #[test]
    fn disabled_skill_commands_keep_the_catalog_without_registering_commands() {
        let skill = SkillInfo {
            name: "catalog-only".to_string(),
            description: "Visible to the model".to_string(),
            file_path: "/catalog-only/SKILL.md".into(),
            content: "Use this skill when relevant.".to_string(),
            disable_model_invocation: false,
        };
        let runtime = PiRuntime::builder()
            .plugin(SkillsPlugin {
                catalog: SkillCatalog::from_skills([skill]),
                enable_commands: false,
                prompt_projector: None,
                activity_observer: None,
            })
            .build()
            .unwrap();

        assert!(runtime.command_specs().is_empty());
    }

    #[test]
    fn explicit_skill_invocation_formats_location_references_and_task() {
        let skill = SkillInfo {
            name: "inspect".to_string(),
            description: "Inspect things".to_string(),
            file_path: "/project/.pi/skills/inspect/SKILL.md".into(),
            content: "Use inspection tools.".to_string(),
            disable_model_invocation: false,
        };

        assert_eq!(
            render_skill_invocation(&skill, "Check errors."),
            "<skill name=\"inspect\" location=\"/project/.pi/skills/inspect/SKILL.md\">\nReferences are relative to /project/.pi/skills/inspect.\n\nUse inspection tools.\n</skill>\n\nCheck errors."
        );
    }

    #[test]
    fn skill_commands_use_registry_duplicate_checks() {
        let skill = SkillInfo {
            name: "same".to_string(),
            description: "duplicate fixture".to_string(),
            file_path: "/same/SKILL.md".into(),
            content: "body".to_string(),
            disable_model_invocation: false,
        };
        let error = match PiRuntime::builder()
            .plugin(SkillsPlugin::from_skills([skill.clone(), skill]))
            .build()
        {
            Ok(_) => panic!("duplicate skill commands must fail registration"),
            Err(error) => error,
        };
        assert!(
            error
                .to_string()
                .contains("duplicate command name: skill:same")
        );
    }

    #[tokio::test]
    async fn before_agent_start_contributes_visible_catalog_with_read() {
        let plugin = SkillsPlugin::from_skills([
            SkillInfo {
                name: "visible".into(),
                description: "visible description".into(),
                file_path: "/visible/SKILL.md".into(),
                content: "visible content".into(),
                disable_model_invocation: false,
            },
            SkillInfo {
                name: "hidden".into(),
                description: "hidden description".into(),
                file_path: "/hidden/SKILL.md".into(),
                content: "hidden content".into(),
                disable_model_invocation: true,
            },
        ]);
        let (_, signal) = AbortHandle::new();
        let patch = plugin
            .before_agent_start(
                AgentPluginContext::unavailable_for_testing(
                    PluginId::new("skills"),
                    RunId::new("run"),
                    "/tmp".into(),
                    signal,
                ),
                BeforeAgentStartEvent {
                    prompt_state: None,
                    system_prompt: "base".into(),
                    input_messages: Vec::new(),
                    active_tools: vec!["read".into()],
                    provider_id: ProviderId::new("provider"),
                    model_id: ModelId::new("model"),
                },
            )
            .await
            .unwrap();
        assert_eq!(patch.prompt_contributions.len(), 1);
        assert_eq!(patch.prompt_contributions[0].name, "visible");
        assert!(
            !patch.prompt_contributions[0]
                .text
                .contains("visible content")
        );
        let prompt = patch.system_prompt.unwrap();
        assert!(prompt.contains(&patch.prompt_contributions[0].text));
        assert!(prompt.starts_with("base"));
        assert!(prompt.contains("<name>visible</name>"));
        assert!(!prompt.contains("<name>hidden</name>"));
    }

    #[test]
    fn skill_reader_prefers_declared_readers_and_supports_indirect_loadouts() {
        for (selected, hidden, expected) in [
            (vec!["read", "bash"], vec![], Some(SkillFileReadTool::Read)),
            (vec!["bash"], vec![], Some(SkillFileReadTool::Bash)),
            (
                vec!["read", "bash"],
                vec!["read"],
                Some(SkillFileReadTool::Bash),
            ),
            (
                vec!["read"],
                vec!["read"],
                Some(SkillFileReadTool::Indirect),
            ),
            (
                vec!["bash"],
                vec!["bash"],
                Some(SkillFileReadTool::Indirect),
            ),
            (vec!["write"], vec![], None),
        ] {
            assert_eq!(
                SkillFileReadTool::from_selection(
                    &selected.into_iter().map(str::to_string).collect::<Vec<_>>(),
                    &hidden.into_iter().map(str::to_string).collect::<Vec<_>>(),
                ),
                expected,
            );
        }
    }

    #[tokio::test]
    async fn bash_only_sessions_receive_the_skill_catalog() {
        let plugin = SkillsPlugin::from_skills([SkillInfo {
            name: "inspect".into(),
            description: "Inspect things".into(),
            file_path: "/skills/inspect/SKILL.md".into(),
            content: "body".into(),
            disable_model_invocation: false,
        }]);
        let (_, signal) = AbortHandle::new();
        let patch = plugin
            .before_agent_start(
                AgentPluginContext::unavailable_for_testing(
                    PluginId::new("skills"),
                    RunId::new("run"),
                    "/project".into(),
                    signal,
                ),
                BeforeAgentStartEvent {
                    prompt_state: None,
                    system_prompt: "base".into(),
                    input_messages: Vec::new(),
                    active_tools: vec!["bash".into()],
                    provider_id: ProviderId::new("provider"),
                    model_id: ModelId::new("model"),
                },
            )
            .await
            .unwrap();
        let prompt = patch.system_prompt.unwrap();
        assert!(prompt.contains("Use bash to load a skill's file"));
        assert!(prompt.contains("Resolve relative paths against the skill's directory (parent of SKILL.md). Use absolute paths in tool calls."));
        assert!(!prompt.contains("Use the read tool"));
        assert!(prompt.contains("<name>inspect</name>"));
    }

    #[test]
    fn model_visible_catalog_escapes_every_xml_field_and_preserves_order() {
        let catalog = format_skills_for_prompt(
            &[
                SkillInfo {
                    name: "a&b".into(),
                    description: "Use <this> & \"that\" 'now'".into(),
                    file_path: "/skills/<bad>&\"quoted\"/SKILL.md".into(),
                    content: "first".into(),
                    disable_model_invocation: false,
                },
                SkillInfo {
                    name: "hidden".into(),
                    description: "must not be rendered".into(),
                    file_path: "/hidden/SKILL.md".into(),
                    content: "hidden".into(),
                    disable_model_invocation: true,
                },
                SkillInfo {
                    name: "second".into(),
                    description: "second".into(),
                    file_path: "/second/SKILL.md".into(),
                    content: "second".into(),
                    disable_model_invocation: false,
                },
            ],
            SkillFileReadTool::Read,
        );

        let prompt = &catalog.prompt;
        assert_eq!(
            catalog
                .contributions
                .iter()
                .map(|part| part.name.as_str())
                .collect::<Vec<_>>(),
            ["a&b", "second"]
        );
        for part in &catalog.contributions {
            assert_eq!(part.category, pi_core::ContextCategory::Skills);
            assert!(prompt.contains(&part.text));
            assert!(part.text.starts_with("  <skill>\n"));
            assert!(part.text.ends_with("  </skill>\n"));
            assert!(!part.text.contains("<available_skills>"));
        }
        assert!(prompt.contains("<name>a&amp;b</name>"));
        assert!(prompt.contains(
            "<description>Use &lt;this&gt; &amp; &quot;that&quot; &apos;now&apos;</description>"
        ));
        assert!(
            prompt.contains(
                "<location>/skills/&lt;bad&gt;&amp;&quot;quoted&quot;/SKILL.md</location>"
            )
        );
        assert!(!prompt.contains("<name>hidden</name>"));
        assert!(
            prompt.find("<name>a&amp;b</name>").unwrap()
                < prompt.find("<name>second</name>").unwrap()
        );
    }

    #[test]
    fn prompt_projection_selects_private_skills_first_and_reports_missing_names() {
        let directory = tempfile::tempdir().unwrap();
        let local = directory.path().join("local");
        std::fs::create_dir_all(local.join("shared")).unwrap();
        std::fs::create_dir_all(local.join("private")).unwrap();
        std::fs::write(
            local.join("shared/SKILL.md"),
            "---\nname: shared\ndescription: local shared\n---\nlocal",
        )
        .unwrap();
        std::fs::write(
            local.join("private/SKILL.md"),
            "---\nname: private\ndescription: private\n---\nprivate",
        )
        .unwrap();
        let catalog = SkillCatalog::from_skills([
            SkillInfo {
                name: "shared".into(),
                description: "inherited shared".into(),
                file_path: "/inherited/shared/SKILL.md".into(),
                content: "inherited".into(),
                disable_model_invocation: false,
            },
            SkillInfo {
                name: "global".into(),
                description: "global".into(),
                file_path: "/inherited/global/SKILL.md".into(),
                content: "global".into(),
                disable_model_invocation: false,
            },
        ]);

        let selected = catalog.project(&SkillPromptSelection {
            inherit: false,
            names: vec!["shared".into(), "private".into(), "missing".into()],
            additional_paths: vec![local.clone()],
        });
        assert_eq!(
            selected
                .skills()
                .iter()
                .map(|skill| (skill.name.as_str(), skill.description.as_str()))
                .collect::<Vec<_>>(),
            vec![("shared", "local shared"), ("private", "private")]
        );
        assert_eq!(selected.warnings().len(), 1);
        assert!(selected.warnings()[0].contains("missing"));

        let inherited = catalog.project(&SkillPromptSelection {
            inherit: true,
            names: vec!["shared".into(), "private".into()],
            additional_paths: vec![local],
        });
        assert_eq!(
            inherited
                .skills()
                .iter()
                .map(|skill| (skill.name.as_str(), skill.description.as_str()))
                .collect::<Vec<_>>(),
            vec![
                ("shared", "local shared"),
                ("global", "global"),
                ("private", "private"),
            ]
        );
    }

    #[test]
    fn loader_owns_discovery_and_first_root_wins_collisions() {
        let directory = tempfile::tempdir().unwrap();
        let agent_dir = directory.path().join("agent");
        let cwd = directory.path().join("project");
        std::fs::create_dir_all(agent_dir.join("skills/a")).unwrap();
        std::fs::create_dir_all(cwd.join(".pi/skills/b")).unwrap();
        let body = "---\nname: same\ndescription: test\n---\nbody";
        std::fs::write(agent_dir.join("skills/a/SKILL.md"), body).unwrap();
        std::fs::write(cwd.join(".pi/skills/b/SKILL.md"), body).unwrap();

        let (skills, diagnostics) = load_skill_roots(skill_roots_with_home(
            &cwd,
            &agent_dir,
            &[],
            true,
            true,
            None,
        ));

        assert_eq!(skills.len(), 1);
        assert_eq!(skills[0].file_path, cwd.join(".pi/skills/b/SKILL.md"));
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].kind, SkillDiagnosticKind::Collision);
    }

    #[test]
    fn default_roots_preserve_product_order_with_user_agents_skills_last() {
        let directory = tempfile::tempdir().unwrap();
        let repo = directory.path().join("repo");
        let cwd = repo.join("packages/app");
        let agent_dir = directory.path().join("agent");
        let home = directory.path().join("home");
        let managed = agent_dir.join("managed/skills");
        let extra = vec![PathBuf::from("configured-skills"), managed.clone()];
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(&cwd).unwrap();

        assert_eq!(
            skill_roots_with_home(&cwd, &agent_dir, &extra, true, true, Some(&home)),
            vec![
                cwd.join(".pi/skills"),
                repo.join(".hermes/skills"),
                cwd.join(".agents/skills"),
                repo.join("packages/.agents/skills"),
                repo.join(".agents/skills"),
                agent_dir.join("skills"),
                cwd.join("configured-skills"),
                managed.clone(),
                home.join(".agents/skills"),
            ]
        );
        assert_eq!(
            skill_roots_with_home(&cwd, &agent_dir, &extra, false, true, Some(&home)),
            vec![cwd.join("configured-skills"), managed]
        );
        assert_eq!(
            skill_roots_with_home(&cwd, &agent_dir, &[], true, false, None),
            vec![agent_dir.join("skills")]
        );
        assert_eq!(
            skill_roots_with_home(&cwd, &agent_dir, &[], true, false, Some(Path::new("home"))),
            vec![agent_dir.join("skills"), cwd.join("home/.agents/skills")]
        );
    }

    #[test]
    fn user_agents_default_is_trusted_even_at_home_and_respects_include_defaults() {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().join("home");
        let agent_dir = directory.path().join("agent");
        let user_root = home.join(".agents/skills");
        std::fs::create_dir_all(home.join(".git")).unwrap();
        std::fs::create_dir_all(home.join(".pi/skills/broken")).unwrap();
        std::fs::write(
            home.join(".pi/skills/broken/SKILL.md"),
            "invalid project skill",
        )
        .unwrap();
        std::fs::create_dir_all(user_root.join("user-only")).unwrap();
        std::fs::write(
            user_root.join("user-only/SKILL.md"),
            "---\nname: user-only\ndescription: User skill\n---\nbody",
        )
        .unwrap();

        let trusted_roots = skill_roots_with_home(&home, &agent_dir, &[], true, true, Some(&home));
        assert_eq!(
            trusted_roots
                .iter()
                .filter(|root| **root == user_root)
                .count(),
            1
        );
        assert_eq!(trusted_roots.last(), Some(&user_root));
        let untrusted_roots =
            skill_roots_with_home(&home, &agent_dir, &[], true, false, Some(&home));
        assert_eq!(
            untrusted_roots,
            vec![agent_dir.join("skills"), user_root.clone()]
        );
        let (skills, diagnostics) = load_skill_roots(untrusted_roots);
        assert!(diagnostics.is_empty());
        assert_eq!(skills.len(), 1);
        assert_eq!(skills[0].name, "user-only");

        for trusted in [false, true] {
            assert!(
                skill_roots_with_home(&home, &agent_dir, &[], false, trusted, Some(&home))
                    .is_empty()
            );
            // Explicitly supplied paths remain available even when defaults are disabled.
            assert_eq!(
                skill_roots_with_home(
                    &home,
                    &agent_dir,
                    std::slice::from_ref(&user_root),
                    false,
                    trusted,
                    Some(&home)
                ),
                vec![user_root.clone()]
            );
        }
    }

    #[test]
    fn user_agents_default_keeps_explicit_collision_winner_and_deduplicates_files() {
        let directory = tempfile::tempdir().unwrap();
        let cwd = directory.path().join("project");
        let agent_dir = directory.path().join("agent");
        let home = directory.path().join("home");
        let user_root = home.join(".agents/skills");
        let explicit = directory.path().join("explicit");
        for root in [&explicit, &user_root] {
            std::fs::create_dir_all(root.join("shared")).unwrap();
            std::fs::write(
                root.join("shared/SKILL.md"),
                "---\nname: shared\ndescription: Shared skill\n---\nbody",
            )
            .unwrap();
        }
        let extra = vec![explicit.clone(), user_root.clone()];
        let (skills, diagnostics) = load_skill_roots(skill_roots_with_home(
            &cwd,
            &agent_dir,
            &extra,
            true,
            false,
            Some(&home),
        ));
        assert_eq!(skills.len(), 1);
        assert_eq!(skills[0].file_path, explicit.join("shared/SKILL.md"));
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].kind, SkillDiagnosticKind::Collision);
        assert_eq!(diagnostics[0].path, user_root.join("shared/SKILL.md"));

        #[cfg(unix)]
        {
            let alias = directory.path().join("user-alias");
            std::os::unix::fs::symlink(&user_root, &alias).unwrap();
            let (skills, diagnostics) = load_skill_roots(skill_roots_with_home(
                &cwd,
                &agent_dir,
                std::slice::from_ref(&alias),
                true,
                false,
                Some(&home),
            ));
            assert_eq!(skills.len(), 1);
            assert_eq!(skills[0].file_path, alias.join("shared/SKILL.md"));
            assert!(diagnostics.is_empty());
        }
    }

    #[test]
    fn sourced_loader_preserves_caller_provenance_on_skills_and_diagnostics() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("user");
        std::fs::create_dir_all(root.join("example")).unwrap();
        std::fs::create_dir_all(root.join("broken")).unwrap();
        std::fs::write(
            root.join("example/SKILL.md"),
            "---\nname: example\ndescription: Example\n---\nbody",
        )
        .unwrap();
        std::fs::write(root.join("broken/SKILL.md"), "---\nname: broken\n---\nbody").unwrap();

        let catalog = load_sourced_skills([SkillSourceInput {
            path: root,
            source: ("user".to_string(), 7_u32),
        }]);

        assert_eq!(catalog.skills.len(), 1);
        assert_eq!(catalog.skills[0].skill.name, "example");
        assert_eq!(catalog.skills[0].source, ("user".to_string(), 7));
        assert_eq!(catalog.diagnostics.len(), 1);
        assert_eq!(catalog.diagnostics[0].source, ("user".to_string(), 7));
        assert!(catalog.diagnostics[0].message.contains("description"));
    }

    #[test]
    fn root_documentation_without_skill_metadata_is_silently_ignored() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("skills");
        std::fs::create_dir_all(root.join("nested-skill")).unwrap();
        std::fs::write(root.join("README.md"), "# Shared skills\n\nDocumentation.").unwrap();
        std::fs::write(root.join("AGENTS.md"), "# Agent notes").unwrap();
        std::fs::write(
            root.join("CLAUDE.md"),
            "---\ndescription: [invalid\n---\nDocumentation.",
        )
        .unwrap();
        std::fs::write(
            root.join("root.md"),
            "---\ndescription: Root skill\n---\nRoot content",
        )
        .unwrap();
        std::fs::write(
            root.join("nested-skill/SKILL.md"),
            "---\nname: nested-skill\ndescription: Nested skill\n---\nNested content",
        )
        .unwrap();
        let mut options = SkillLoaderOptions::new(directory.path(), directory.path().join("agent"));
        options.include_defaults = false;
        options.additional_paths = vec![root];

        let plugin = SkillsPlugin::load(options);

        assert!(plugin.diagnostics().is_empty());
        let mut names = plugin
            .skills()
            .iter()
            .map(|skill| skill.name.as_str())
            .collect::<Vec<_>>();
        names.sort_unstable();
        assert_eq!(names, vec!["nested-skill", "skills"]);
    }

    #[cfg(unix)]
    #[test]
    fn loader_follows_symlinked_skill_directories_without_rewriting_the_visible_path() {
        use std::os::unix::fs::symlink;

        let directory = tempfile::tempdir().unwrap();
        let actual = directory.path().join("actual/example");
        let linked = directory.path().join("skills-link");
        std::fs::create_dir_all(&actual).unwrap();
        std::fs::write(
            actual.join("SKILL.md"),
            "---\nname: example\ndescription: Example skill\n---\nbody",
        )
        .unwrap();
        symlink(directory.path().join("actual"), &linked).unwrap();
        let mut options = SkillLoaderOptions::new(directory.path(), directory.path().join("agent"));
        options.include_defaults = false;
        options.additional_paths = vec![linked.clone()];

        let plugin = SkillsPlugin::load(options);

        assert!(plugin.diagnostics().is_empty());
        assert_eq!(plugin.skills().len(), 1);
        assert_eq!(plugin.skills()[0].name, "example");
        assert_eq!(
            plugin.skills()[0].file_path,
            linked.join("example/SKILL.md")
        );
    }

    #[test]
    fn untrusted_projects_only_load_user_skill_roots() {
        let directory = tempfile::tempdir().unwrap();
        let agent_dir = directory.path().join("agent");
        let cwd = directory.path().join("project");
        std::fs::create_dir_all(agent_dir.join("skills/global")).unwrap();
        std::fs::create_dir_all(cwd.join(".pi/skills/project")).unwrap();
        std::fs::write(
            agent_dir.join("skills/global/SKILL.md"),
            "---\nname: global\ndescription: global\n---\nbody",
        )
        .unwrap();
        std::fs::write(
            cwd.join(".pi/skills/project/SKILL.md"),
            "---\nname: project\ndescription: project\n---\nbody",
        )
        .unwrap();
        let (skills, diagnostics) = load_skill_roots(skill_roots_with_home(
            &cwd,
            &agent_dir,
            &[],
            true,
            false,
            None,
        ));

        assert!(diagnostics.is_empty());
        assert_eq!(
            skills
                .iter()
                .map(|skill| skill.name.as_str())
                .collect::<Vec<_>>(),
            vec!["global"]
        );
    }

    #[test]
    fn trusted_projects_search_ancestor_agents_skills_to_git_root() {
        let directory = tempfile::tempdir().unwrap();
        let repo = directory.path().join("repo");
        let cwd = repo.join("packages/app");
        let agent_dir = directory.path().join("agent");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(cwd.clone()).unwrap();
        std::fs::create_dir_all(repo.join(".agents/skills/shared")).unwrap();
        std::fs::write(
            repo.join(".agents/skills/shared/SKILL.md"),
            "---\nname: shared\ndescription: shared\n---\nbody",
        )
        .unwrap();

        let plugin = SkillsPlugin::load(SkillLoaderOptions::new(&cwd, &agent_dir));

        assert!(plugin.skills().iter().any(|skill| skill.name == "shared"));
    }

    #[test]
    fn trusted_projects_load_hermes_native_repo_skills() {
        let directory = tempfile::tempdir().unwrap();
        let repo = directory.path().join("repo");
        let cwd = repo.join("packages/app");
        let agent_dir = directory.path().join("agent");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::create_dir_all(repo.join(".hermes/skills/release")).unwrap();
        std::fs::write(
            repo.join(".hermes/skills/release/SKILL.md"),
            "---\nname: release\ndescription: release this repository\n---\nbody",
        )
        .unwrap();

        let plugin = SkillsPlugin::load(SkillLoaderOptions::new(&cwd, &agent_dir));

        assert!(plugin.skills().iter().any(|skill| skill.name == "release"));
    }

    #[test]
    fn untrusted_projects_do_not_load_hermes_native_repo_skills() {
        let directory = tempfile::tempdir().unwrap();
        let repo = directory.path().join("repo");
        let agent_dir = directory.path().join("agent");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(repo.join(".hermes/skills/release")).unwrap();
        std::fs::write(
            repo.join(".hermes/skills/release/SKILL.md"),
            "---\nname: release\ndescription: release this repository\n---\nbody",
        )
        .unwrap();
        let mut options = SkillLoaderOptions::new(&repo, &agent_dir);
        options.project_trusted = false;

        let plugin = SkillsPlugin::load(options);

        assert!(
            !plugin
                .skills()
                .iter()
                .any(|skill| skill.file_path.starts_with(&repo))
        );
    }

    #[tokio::test]
    async fn reload_rescans_skill_catalog_as_part_of_the_next_generation() {
        let directory = tempfile::tempdir().unwrap();
        let agent_dir = directory.path().join("agent");
        let cwd = directory.path().join("project");
        std::fs::create_dir_all(agent_dir.join("skills/one")).unwrap();
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::write(
            agent_dir.join("skills/one/SKILL.md"),
            "---\nname: one\ndescription: first\n---\nbody",
        )
        .unwrap();
        let options = SkillLoaderOptions::new(&cwd, &agent_dir);
        let runtime = PiRuntime::builder()
            .provider_plugin(ScriptedProviderPlugin::scripted([]))
            .plugin_factory(move || SkillsPlugin::load(options.clone()))
            .system_prompt(pi_runtime::SystemPrompt::Final(
                "Test assistant".to_string(),
            ))
            .build()
            .unwrap();
        assert!(
            runtime
                .command_specs()
                .iter()
                .any(|spec| spec.name == "skill:one")
        );
        let Some(CommandOutcome::TransformInput(initial)) =
            runtime.execute_command("/skill:one").await.unwrap()
        else {
            panic!("expected skill expansion")
        };
        assert!(initial.contains("body"));

        std::fs::write(
            agent_dir.join("skills/one/SKILL.md"),
            "---\nname: one\ndescription: updated\n---\nnew body",
        )
        .unwrap();
        let Some(CommandOutcome::TransformInput(before_reload)) =
            runtime.execute_command("/skill:one").await.unwrap()
        else {
            panic!("expected skill expansion")
        };
        assert!(before_reload.contains("\nbody\n</skill>"));
        assert!(!before_reload.contains("new body"));

        std::fs::create_dir_all(agent_dir.join("skills/two")).unwrap();
        std::fs::write(
            agent_dir.join("skills/two/SKILL.md"),
            "---\nname: two\ndescription: second\n---\nbody",
        )
        .unwrap();
        runtime.reload().await.unwrap();

        assert!(
            runtime
                .command_specs()
                .iter()
                .any(|spec| spec.name == "skill:two")
        );
        let Some(CommandOutcome::TransformInput(after_reload)) =
            runtime.execute_command("/skill:one").await.unwrap()
        else {
            panic!("expected skill expansion")
        };
        assert!(after_reload.contains("new body"));
        assert_eq!(runtime.generation(), 2);
    }

    #[test]
    fn parallel_skill_loading_preserves_deterministic_order_collisions_warnings_and_symlink_dedup()
    {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("skills");
        for index in 0..24 {
            let dir = root.join(format!("s-{index:02}"));
            std::fs::create_dir_all(&dir).unwrap();
            let content = if index == 5 {
                "---\nname: dup-skill\ndescription: first winner\n---\nbody".to_string()
            } else if index == 19 {
                "---\nname: dup-skill\ndescription: second loser\n---\nbody".to_string()
            } else if index == 12 {
                "---\nname: broken-skill\n---\nmissing description".to_string()
            } else {
                format!("---\nname: skill-{index:02}\ndescription: desc-{index}\n---\nbody-{index}")
            };
            std::fs::write(dir.join("SKILL.md"), content).unwrap();
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(root.join("s-00"), root.join("s-00-link")).unwrap();

        let mut options = SkillLoaderOptions::new(directory.path(), directory.path());
        options.include_defaults = false;
        options.additional_paths = vec![root];

        let catalog = SkillCatalog::load(&options);
        assert_eq!(catalog.skills().len(), 22);
        let names = catalog
            .skills()
            .iter()
            .map(|skill| skill.name.as_str())
            .collect::<Vec<_>>();
        assert_eq!(names[0], "skill-00");
        assert_eq!(names[5], "dup-skill");
        assert_eq!(catalog.skills()[5].description, "first winner");
        assert!(catalog.diagnostics().iter().any(|diag| {
            diag.kind == SkillDiagnosticKind::Collision && diag.message.contains("dup-skill")
        }));
        assert!(catalog.diagnostics().iter().any(|diag| {
            diag.kind == SkillDiagnosticKind::Warning && diag.message.contains("description")
        }));
    }
}
