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
    path::absolute_from_current_dir as absolute,
    text::escape_xml,
};
use serde::{Deserialize, Serialize};

pub mod management;
mod patterns;

pub use patterns::{has_glob_pattern, is_override_pattern, is_pattern, split_patterns};
use patterns::{is_enabled_by_overrides, is_enabled_by_patterns, normalize_lexical};

const CONFIG_DIR_NAME: &str = ".pi";
const AGENTS_DIR_NAME: &str = ".agents";
const MAX_NAME_LENGTH: usize = 64;
const MAX_DESCRIPTION_LENGTH: usize = 1024;
const IGNORE_FILE_NAMES: [&str; 3] = [".gitignore", ".ignore", ".fdignore"];

/// How markdown files are discovered inside a skill directory root.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillDiscoveryMode {
    /// Default `.pi/skills` and explicit-path rules: load direct `.md` children at root
    /// and recurse into subdirectories looking for `SKILL.md`.
    #[default]
    Pi,
    /// Agent Skills `.agents/skills` rules: skip direct non-`SKILL.md` files at root
    /// and load `.md` / `SKILL.md` files inside subdirectories.
    Agents,
}

/// Precedence tier used when resolving skill roots (lower wins collisions).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillPrecedenceTier {
    /// Explicit CLI `-e` package skills (survives `--no-skills`).
    ExplicitPackage,
    /// Workspace or project `settings.skills` entries (legacy Pi rank 0).
    ProjectConfig,
    /// Trusted project auto-discovered roots and `project_additional_paths` (legacy Pi rank 1).
    ProjectAuto,
    /// User `settings.skills` entries (legacy Pi rank 2).
    UserConfig,
    /// User auto-discovered roots (`<agent-dir>/skills`, `user_additional_paths`, `~/.agents/skills`; legacy Pi rank 3).
    UserAuto,
    /// Configured package skills (legacy Pi rank 4).
    Package,
    /// Generic caller-supplied `additional_paths`.
    #[default]
    Additional,
    /// Direct CLI `--skill <path>` fallback paths (survives `--no-skills`).
    CliFallback,
    /// Extension `resources_discover` skill paths (survives `--no-skills`).
    Discovered,
}

/// Scoped `+`/`-`/`!` override patterns applied to auto-discovered default skill roots.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillOverridePatterns {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_base: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub project_patterns: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_base: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub user_patterns: Vec<String>,
}

/// One configured skill root or file with provenance, precedence tier, and pattern filter rules.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillPathEntry {
    pub path: PathBuf,
    #[serde(default)]
    pub tier: SkillPrecedenceTier,
    #[serde(default)]
    pub mode: SkillDiscoveryMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_info: Option<pi_plugin::CommandSourceInfo>,
    #[serde(default)]
    pub report_missing: bool,
    #[serde(default)]
    pub report_non_markdown: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub patterns: Vec<String>,
    #[serde(default)]
    pub overrides_only: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pattern_base_dir: Option<PathBuf>,
}

impl SkillPathEntry {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            tier: SkillPrecedenceTier::Additional,
            mode: SkillDiscoveryMode::Pi,
            source_info: None,
            report_missing: false,
            report_non_markdown: false,
            patterns: Vec::new(),
            overrides_only: false,
            pattern_base_dir: None,
        }
    }

    pub fn with_tier(mut self, tier: SkillPrecedenceTier) -> Self {
        self.tier = tier;
        self
    }

    pub fn with_mode(mut self, mode: SkillDiscoveryMode) -> Self {
        self.mode = mode;
        self
    }

    pub fn with_source_info(mut self, source_info: pi_plugin::CommandSourceInfo) -> Self {
        self.source_info = Some(source_info);
        self
    }

    pub fn report_missing(mut self, report_missing: bool) -> Self {
        self.report_missing = report_missing;
        self
    }

    pub fn report_non_markdown(mut self, report_non_markdown: bool) -> Self {
        self.report_non_markdown = report_non_markdown;
        self
    }

    pub fn with_patterns(mut self, patterns: Vec<String>, base_dir: impl Into<PathBuf>) -> Self {
        self.patterns = patterns;
        self.pattern_base_dir = Some(base_dir.into());
        self
    }

    pub fn overrides_only(mut self, overrides_only: bool) -> Self {
        self.overrides_only = overrides_only;
        self
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillLoaderOptions {
    pub cwd: PathBuf,
    pub agent_dir: PathBuf,
    /// Domain-contributed project-tier roots (trust-gated, resolved after `.pi/skills` and before ancestor `.agents/skills`).
    #[serde(default)]
    pub project_additional_paths: Vec<PathBuf>,
    /// Domain-contributed user-tier roots (resolved after `<agent-dir>/skills` and before `~/.agents/skills`).
    #[serde(default)]
    pub user_additional_paths: Vec<PathBuf>,
    pub additional_paths: Vec<PathBuf>,
    /// Explicitly tiered and provenance-tagged skill paths.
    #[serde(default)]
    pub sourced_paths: Vec<SkillPathEntry>,
    /// Scoped `+`/`-`/`!` override patterns applied to auto-discovered default roots.
    #[serde(default)]
    pub default_override_patterns: SkillOverridePatterns,
    /// Trailing CLI `--skill` fallback paths evaluated after enabled resources.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fallback_paths: Vec<PathBuf>,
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
            project_additional_paths: Vec::new(),
            user_additional_paths: Vec::new(),
            additional_paths: Vec::new(),
            sourced_paths: Vec::new(),
            default_override_patterns: SkillOverridePatterns::default(),
            fallback_paths: Vec::new(),
            include_defaults: true,
            enable_commands: true,
            project_trusted: true,
        }
    }
}

/// Provenance of a [`SkillInfo`] definition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SkillOrigin {
    /// Pure in-memory skill without any local filesystem path.
    Inline,
    /// Local skill file on disk.
    File { path: PathBuf },
}

impl SkillOrigin {
    pub fn is_inline(&self) -> bool {
        matches!(self, Self::Inline)
    }

    pub fn file_path(&self) -> Option<&Path> {
        match self {
            Self::Inline => None,
            Self::File { path } => Some(path.as_path()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillInfo {
    pub name: String,
    pub description: String,
    pub origin: SkillOrigin,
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
            origin: SkillOrigin::Inline,
            content: content.into(),
            disable_model_invocation: false,
        }
    }

    /// Constructs a file-backed skill definition.
    pub fn from_file(
        name: impl Into<String>,
        description: impl Into<String>,
        file_path: impl Into<PathBuf>,
        content: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            origin: SkillOrigin::File {
                path: file_path.into(),
            },
            content: content.into(),
            disable_model_invocation: false,
        }
    }

    pub fn with_disable_model_invocation(mut self, disable: bool) -> Self {
        self.disable_model_invocation = disable;
        self
    }

    pub fn is_inline(&self) -> bool {
        self.origin.is_inline()
    }

    pub fn file_path(&self) -> Option<&Path> {
        self.origin.file_path()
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
        let file_path = skill.file_path().map(Path::to_path_buf).unwrap_or_default();
        let base_dir = skill
            .file_path()
            .and_then(Path::parent)
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();
        Self {
            name: skill.name.clone(),
            description: skill.description.clone(),
            file_path,
            base_dir,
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
            origin: if skill.file_path.as_os_str().is_empty() {
                SkillOrigin::Inline
            } else {
                SkillOrigin::File {
                    path: skill.file_path.clone(),
                }
            },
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
pub struct SkillCollision {
    pub name: String,
    pub winner_path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillDiagnostic {
    pub kind: SkillDiagnosticKind,
    pub message: String,
    pub path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collision: Option<SkillCollision>,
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
    pub collision: Option<SkillCollision>,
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
        let entries = resolve_skill_entries(options);
        let (skills, diagnostics, command_sources) = load_skill_entries(&entries);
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

    pub fn source_info(&self, skill: &SkillInfo) -> pi_plugin::CommandSourceInfo {
        skill
            .file_path()
            .and_then(|path| self.command_sources.get(path))
            .cloned()
            .unwrap_or_else(|| skill_source_info(skill))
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

    pub fn source_info(&self, skill: &SkillInfo) -> pi_plugin::CommandSourceInfo {
        self.catalog.source_info(skill)
    }

    pub fn prompt_entry(&self, skill: &SkillInfo) -> SkillPromptEntry {
        let mut entry = SkillPromptEntry::from(skill);
        entry.source_info =
            serde_json::to_value(self.source_info(skill)).unwrap_or(serde_json::Value::Null);
        entry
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
        let entry = SkillPathEntry::new(normalize_lexical(&absolute(&input.path)));
        let (skills, diagnostics, _) = load_skill_entries(&[entry]);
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
                        collision: diagnostic.collision,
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
    match &skill.origin {
        SkillOrigin::Inline => pi_plugin::CommandSourceInfo {
            path: String::new(),
            source: "inline".to_string(),
            scope: pi_plugin::CommandSourceScope::Temporary,
            origin: pi_plugin::CommandSourceOrigin::TopLevel,
            base_dir: None,
            changelog_path: None,
        },
        SkillOrigin::File { path } => pi_plugin::CommandSourceInfo {
            path: path.to_string_lossy().into_owned(),
            source: "local".to_string(),
            scope: pi_plugin::CommandSourceScope::Temporary,
            origin: pi_plugin::CommandSourceOrigin::TopLevel,
            base_dir: path
                .parent()
                .map(|parent| parent.to_string_lossy().into_owned()),
            changelog_path: None,
        },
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
    let block = match &skill.origin {
        SkillOrigin::Inline => format!(
            "<skill name=\"{}\">\n{}\n</skill>",
            escape_xml(&skill.name),
            skill.content
        ),
        SkillOrigin::File { path } => {
            let base_dir = path
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .unwrap_or_else(|| std::path::Path::new("."));
            format!(
                "<skill name=\"{}\" location=\"{}\">\nReferences are relative to {}.\n\n{}\n</skill>",
                skill.name,
                path.display(),
                base_dir.display(),
                skill.content
            )
        }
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
                source_info: self.catalog.source_info(skill),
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
                    .map(|skill| self.prompt_entry(skill))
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

pub(crate) fn skill_roots(options: &SkillLoaderOptions) -> Vec<PathBuf> {
    resolve_skill_entries(options)
        .into_iter()
        .map(|entry| entry.path)
        .collect()
}

fn resolve_skill_entries(options: &SkillLoaderOptions) -> Vec<SkillPathEntry> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    resolve_skill_entries_with_home(options, home.as_deref())
}

fn resolve_against_cwd(path: &Path, cwd: &Path) -> PathBuf {
    let resolved = if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    };
    normalize_lexical(&resolved)
}

fn base_dir_for_root(root: &Path) -> String {
    if root.is_file() {
        root.parent().unwrap_or(root)
    } else {
        root
    }
    .to_string_lossy()
    .into_owned()
}

fn resolve_skill_entries_with_home(
    options: &SkillLoaderOptions,
    home: Option<&Path>,
) -> Vec<SkillPathEntry> {
    let cwd = normalize_lexical(&absolute(&options.cwd));
    let agent_dir = normalize_lexical(&absolute(&options.agent_dir));
    let user_skills =
        home.map(|home| resolve_against_cwd(&home.join(AGENTS_DIR_NAME).join("skills"), &cwd));
    let project_base = options
        .default_override_patterns
        .project_base
        .as_deref()
        .map(|base| resolve_against_cwd(base, &cwd))
        .unwrap_or_else(|| cwd.join(CONFIG_DIR_NAME));
    let user_base = options
        .default_override_patterns
        .user_base
        .as_deref()
        .map(|base| resolve_against_cwd(base, &cwd))
        .unwrap_or_else(|| agent_dir.clone());
    let project_patterns = &options.default_override_patterns.project_patterns;
    let user_patterns = &options.default_override_patterns.user_patterns;

    let mut entries = Vec::new();
    if options.include_defaults && options.project_trusted {
        let project_skills_dir = cwd.join(CONFIG_DIR_NAME).join("skills");
        let base_dir = base_dir_for_root(&project_skills_dir);
        entries.push(
            SkillPathEntry::new(project_skills_dir)
                .with_tier(SkillPrecedenceTier::ProjectAuto)
                .with_mode(SkillDiscoveryMode::Pi)
                .with_patterns(project_patterns.clone(), &project_base)
                .overrides_only(true)
                .with_source_info(pi_plugin::CommandSourceInfo {
                    path: String::new(),
                    source: "local".to_string(),
                    scope: pi_plugin::CommandSourceScope::Project,
                    origin: pi_plugin::CommandSourceOrigin::TopLevel,
                    base_dir: Some(base_dir),
                    changelog_path: None,
                }),
        );
    }
    if options.project_trusted {
        for path in &options.project_additional_paths {
            let resolved = resolve_against_cwd(path, &cwd);
            let base_dir = base_dir_for_root(&resolved);
            entries.push(
                SkillPathEntry::new(resolved)
                    .with_tier(SkillPrecedenceTier::ProjectAuto)
                    .with_mode(SkillDiscoveryMode::Pi)
                    .with_patterns(project_patterns.clone(), &project_base)
                    .overrides_only(true)
                    .with_source_info(pi_plugin::CommandSourceInfo {
                        path: String::new(),
                        source: "local".to_string(),
                        scope: pi_plugin::CommandSourceScope::Project,
                        origin: pi_plugin::CommandSourceOrigin::TopLevel,
                        base_dir: Some(base_dir),
                        changelog_path: None,
                    }),
            );
        }
    }
    if options.include_defaults && options.project_trusted {
        for skills_dir in ancestor_agent_skill_dirs(&cwd, user_skills.as_deref()) {
            let agents_base = skills_dir.parent().unwrap_or(&skills_dir).to_path_buf();
            let base_dir = base_dir_for_root(&skills_dir);
            entries.push(
                SkillPathEntry::new(skills_dir)
                    .with_tier(SkillPrecedenceTier::ProjectAuto)
                    .with_mode(SkillDiscoveryMode::Agents)
                    .with_patterns(project_patterns.clone(), &agents_base)
                    .overrides_only(true)
                    .with_source_info(pi_plugin::CommandSourceInfo {
                        path: String::new(),
                        source: "local".to_string(),
                        scope: pi_plugin::CommandSourceScope::Project,
                        origin: pi_plugin::CommandSourceOrigin::TopLevel,
                        base_dir: Some(base_dir),
                        changelog_path: None,
                    }),
            );
        }
    }
    if options.include_defaults {
        let user_skills_dir = agent_dir.join("skills");
        let base_dir = base_dir_for_root(&user_skills_dir);
        entries.push(
            SkillPathEntry::new(user_skills_dir)
                .with_tier(SkillPrecedenceTier::UserAuto)
                .with_mode(SkillDiscoveryMode::Pi)
                .with_patterns(user_patterns.clone(), &user_base)
                .overrides_only(true)
                .with_source_info(pi_plugin::CommandSourceInfo {
                    path: String::new(),
                    source: "local".to_string(),
                    scope: pi_plugin::CommandSourceScope::User,
                    origin: pi_plugin::CommandSourceOrigin::TopLevel,
                    base_dir: Some(base_dir),
                    changelog_path: None,
                }),
        );
    }
    for path in &options.user_additional_paths {
        let resolved = resolve_against_cwd(path, &cwd);
        let base_dir = base_dir_for_root(&resolved);
        entries.push(
            SkillPathEntry::new(resolved)
                .with_tier(SkillPrecedenceTier::UserAuto)
                .with_mode(SkillDiscoveryMode::Pi)
                .with_patterns(user_patterns.clone(), &user_base)
                .overrides_only(true)
                .with_source_info(pi_plugin::CommandSourceInfo {
                    path: String::new(),
                    source: "local".to_string(),
                    scope: pi_plugin::CommandSourceScope::User,
                    origin: pi_plugin::CommandSourceOrigin::TopLevel,
                    base_dir: Some(base_dir),
                    changelog_path: None,
                }),
        );
    }
    if options.include_defaults
        && let Some(user_skills) = user_skills
    {
        let agents_base = user_skills.parent().unwrap_or(&user_skills).to_path_buf();
        let base_dir = base_dir_for_root(&user_skills);
        entries.push(
            SkillPathEntry::new(user_skills)
                .with_tier(SkillPrecedenceTier::UserAuto)
                .with_mode(SkillDiscoveryMode::Agents)
                .with_patterns(user_patterns.clone(), &agents_base)
                .overrides_only(true)
                .with_source_info(pi_plugin::CommandSourceInfo {
                    path: String::new(),
                    source: "local".to_string(),
                    scope: pi_plugin::CommandSourceScope::User,
                    origin: pi_plugin::CommandSourceOrigin::TopLevel,
                    base_dir: Some(base_dir),
                    changelog_path: None,
                }),
        );
    }

    for mut entry in options.sourced_paths.iter().cloned() {
        entry.path = resolve_against_cwd(&entry.path, &cwd);
        if let Some(base) = &entry.pattern_base_dir {
            entry.pattern_base_dir = Some(resolve_against_cwd(base, &cwd));
        }
        entries.push(entry);
    }

    for path in &options.additional_paths {
        let resolved = resolve_against_cwd(path, &cwd);
        let base_dir = base_dir_for_root(&resolved);
        entries.push(
            SkillPathEntry::new(resolved)
                .with_tier(SkillPrecedenceTier::Additional)
                .with_mode(SkillDiscoveryMode::Pi)
                .with_source_info(pi_plugin::CommandSourceInfo {
                    path: String::new(),
                    source: "local".to_string(),
                    scope: pi_plugin::CommandSourceScope::Temporary,
                    origin: pi_plugin::CommandSourceOrigin::TopLevel,
                    base_dir: Some(base_dir),
                    changelog_path: None,
                }),
        );
    }

    for path in &options.fallback_paths {
        let resolved = resolve_against_cwd(path, &cwd);
        entries.push(
            SkillPathEntry::new(resolved)
                .with_tier(SkillPrecedenceTier::CliFallback)
                .with_mode(SkillDiscoveryMode::Pi)
                .report_missing(true)
                .report_non_markdown(true)
                .with_source_info(pi_plugin::CommandSourceInfo {
                    path: String::new(),
                    source: "cli".to_string(),
                    scope: pi_plugin::CommandSourceScope::Temporary,
                    origin: pi_plugin::CommandSourceOrigin::TopLevel,
                    base_dir: None,
                    changelog_path: None,
                }),
        );
    }

    entries.sort_by_key(|entry| entry.tier);
    entries
}

fn load_skill_roots(
    roots: impl IntoIterator<Item = PathBuf>,
) -> (Vec<SkillInfo>, Vec<SkillDiagnostic>) {
    let entries = roots
        .into_iter()
        .map(|path| SkillPathEntry::new(normalize_lexical(&absolute(&path))))
        .collect::<Vec<_>>();
    let (skills, diagnostics, _) = load_skill_entries(&entries);
    (skills, diagnostics)
}

fn load_skill_entries(
    entries: &[SkillPathEntry],
) -> (
    Vec<SkillInfo>,
    Vec<SkillDiagnostic>,
    HashMap<PathBuf, pi_plugin::CommandSourceInfo>,
) {
    let mut skills = Vec::new();
    let mut diagnostics = Vec::new();
    let mut command_sources = HashMap::new();
    let mut names = HashMap::<String, PathBuf>::new();
    let mut real_paths = HashSet::new();
    let mut disabled_auto_paths = HashSet::new();
    for entry in entries {
        collect_skill_entry(
            entry,
            &mut skills,
            &mut diagnostics,
            &mut command_sources,
            &mut names,
            &mut real_paths,
            &mut disabled_auto_paths,
        );
    }
    (skills, diagnostics, command_sources)
}

const PARALLEL_SKILL_LOAD_MIN_FILES: usize = 16;
const MAX_SKILL_LOAD_WORKERS: usize = 8;

fn collect_skill_entry(
    entry: &SkillPathEntry,
    skills: &mut Vec<SkillInfo>,
    diagnostics: &mut Vec<SkillDiagnostic>,
    command_sources: &mut HashMap<PathBuf, pi_plugin::CommandSourceInfo>,
    names: &mut HashMap<String, PathBuf>,
    real_paths: &mut HashSet<PathBuf>,
    disabled_auto_paths: &mut HashSet<PathBuf>,
) {
    let root = &entry.path;
    let metadata = match std::fs::metadata(root) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if entry.report_missing {
                diagnostics.push(SkillDiagnostic {
                    kind: SkillDiagnosticKind::Warning,
                    message: "skill path does not exist".to_string(),
                    path: root.clone(),
                    collision: None,
                });
            }
            return;
        }
        Err(error) => {
            if entry.report_missing {
                diagnostics.push(SkillDiagnostic {
                    kind: SkillDiagnosticKind::Warning,
                    message: error.to_string(),
                    path: root.clone(),
                    collision: None,
                });
            }
            return;
        }
    };

    let discovered = if metadata.is_file() {
        if root.extension().is_none_or(|ext| ext != "md") {
            if entry.report_non_markdown {
                diagnostics.push(SkillDiagnostic {
                    kind: SkillDiagnosticKind::Warning,
                    message: "skill path is not a markdown file".to_string(),
                    path: root.clone(),
                    collision: None,
                });
            }
            return;
        }
        let canonical =
            std::fs::canonicalize(root).unwrap_or_else(|_| normalize_lexical(&absolute(root)));
        let declared = root.file_name().is_some_and(|name| name == "SKILL.md");
        vec![DiscoveredSkillFile {
            path: root.clone(),
            canonical_path: canonical,
            declared,
        }]
    } else if metadata.is_dir() {
        discover_skill_files(root, entry.mode)
    } else {
        return;
    };

    let default_base = if metadata.is_file() {
        root.parent().unwrap_or(root)
    } else {
        root.as_path()
    };
    let pattern_base = entry.pattern_base_dir.as_deref().unwrap_or(default_base);

    let mut candidates = Vec::new();
    for candidate in discovered {
        if entry.overrides_only && disabled_auto_paths.contains(&candidate.canonical_path) {
            continue;
        }
        if !entry.patterns.is_empty() {
            let enabled = if entry.overrides_only {
                is_enabled_by_overrides(&candidate.path, &entry.patterns, pattern_base)
            } else {
                is_enabled_by_patterns(&candidate.path, &entry.patterns, pattern_base)
            };
            if !enabled {
                if !entry.overrides_only {
                    disabled_auto_paths.insert(candidate.canonical_path);
                }
                continue;
            }
        }
        if !real_paths.insert(candidate.canonical_path) {
            continue;
        }
        candidates.push((candidate.path, candidate.declared));
    }

    if candidates.is_empty() {
        return;
    }

    let loaded = load_skill_candidates(&candidates);
    for (parsed, (file, _)) in loaded.into_iter().zip(candidates) {
        for message in parsed.warnings {
            diagnostics.push(SkillDiagnostic {
                kind: SkillDiagnosticKind::Warning,
                message,
                path: file.clone(),
                collision: None,
            });
        }
        if let Some(skill) = parsed.skill {
            if let Some(winner) = names.get(&skill.name) {
                diagnostics.push(SkillDiagnostic {
                    kind: SkillDiagnosticKind::Collision,
                    message: format!(
                        "name {:?} collision; winner: {}",
                        skill.name,
                        winner.display()
                    ),
                    path: file,
                    collision: Some(SkillCollision {
                        name: skill.name,
                        winner_path: winner.clone(),
                    }),
                });
            } else {
                let file_path = skill
                    .file_path()
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| file.clone());
                let mut info = entry
                    .source_info
                    .clone()
                    .unwrap_or_else(|| skill_source_info(&skill));
                info.path = file_path.to_string_lossy().into_owned();
                if info.base_dir.is_none() && info.source != "cli" {
                    info.base_dir = Some(base_dir_for_root(root));
                }
                command_sources.insert(file_path.clone(), info);
                names.insert(skill.name.clone(), file_path);
                skills.push(skill);
            }
        }
    }
}

struct ParsedSkillDocument {
    skill: Option<SkillInfo>,
    warnings: Vec<String>,
}

fn load_skill_candidates(candidates: &[(PathBuf, bool)]) -> Vec<ParsedSkillDocument> {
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
    let user_skills = user_skills.map(|path| normalize_lexical(&absolute(path)));
    let mut roots = Vec::new();
    for ancestor in cwd.ancestors() {
        let skills = normalize_lexical(&ancestor.join(AGENTS_DIR_NAME).join("skills"));
        if user_skills
            .as_ref()
            .is_none_or(|user_skills| normalize_lexical(&absolute(&skills)) != *user_skills)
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

fn load_dir_ignore(dir: &Path) -> Option<ignore::gitignore::Gitignore> {
    let mut builder = ignore::gitignore::GitignoreBuilder::new(dir);
    let mut added = false;
    for filename in IGNORE_FILE_NAMES {
        let path = dir.join(filename);
        if path.is_file() {
            let _ = builder.add(&path);
            added = true;
        }
    }
    added.then(|| builder.build().ok()).flatten()
}

fn is_ignored_by_stack(stack: &[ignore::gitignore::Gitignore], path: &Path, is_dir: bool) -> bool {
    for matcher in stack.iter().rev() {
        match matcher.matched(path, is_dir) {
            ignore::Match::Ignore(_) => return true,
            ignore::Match::Whitelist(_) => return false,
            ignore::Match::None => {}
        }
    }
    false
}

fn discover_skill_files(root: &Path, mode: SkillDiscoveryMode) -> Vec<DiscoveredSkillFile> {
    if !root.is_dir() {
        return Vec::new();
    }
    let canonical_root =
        std::fs::canonicalize(root).unwrap_or_else(|_| normalize_lexical(&absolute(root)));
    let mut visited = HashSet::new();
    if !visited.insert(canonical_root.clone()) {
        return Vec::new();
    }
    let mut ignore_stack = Vec::new();
    let mut files = Vec::new();
    discover_skill_files_inner(
        root,
        &canonical_root,
        0,
        mode,
        &mut ignore_stack,
        &mut visited,
        &mut files,
    );
    files
}

fn discover_skill_files_inner(
    root: &Path,
    canonical_root: &Path,
    depth: usize,
    mode: SkillDiscoveryMode,
    ignore_stack: &mut Vec<ignore::gitignore::Gitignore>,
    visited: &mut HashSet<PathBuf>,
    out: &mut Vec<DiscoveredSkillFile>,
) {
    let pushed_ignore = if let Some(matcher) = load_dir_ignore(root) {
        ignore_stack.push(matcher);
        true
    } else {
        false
    };

    let declared = root.join("SKILL.md");
    if let Ok(meta) = std::fs::symlink_metadata(&declared) {
        let file_type = meta.file_type();
        let canonical_declared = if file_type.is_file() {
            Some(canonical_root.join("SKILL.md"))
        } else if file_type.is_symlink() && declared.is_file() {
            Some(
                std::fs::canonicalize(&declared)
                    .unwrap_or_else(|_| normalize_lexical(&absolute(&declared))),
            )
        } else {
            None
        };
        if let Some(canonical_path) = canonical_declared
            && !is_ignored_by_stack(ignore_stack, &declared, false)
        {
            out.push(DiscoveredSkillFile {
                path: declared,
                canonical_path,
                declared: true,
            });
            if pushed_ignore {
                ignore_stack.pop();
            }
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
    let include_markdown = match mode {
        SkillDiscoveryMode::Pi => depth == 0,
        SkillDiscoveryMode::Agents => depth > 0,
    };
    for entry in entries {
        let file_name = entry.file_name();
        let name = file_name.to_string_lossy();
        if name.starts_with('.') || name == "node_modules" || name == "SKILL.md" {
            continue;
        }
        let path = entry.path();
        match entry.file_type().ok() {
            Some(ft) if ft.is_dir() => {
                if is_ignored_by_stack(ignore_stack, &path, true) {
                    continue;
                }
                let child_canonical = canonical_root.join(&file_name);
                if visited.insert(child_canonical.clone()) {
                    discover_skill_files_inner(
                        &path,
                        &child_canonical,
                        depth + 1,
                        mode,
                        ignore_stack,
                        visited,
                        out,
                    );
                }
            }
            Some(ft) if ft.is_file() => {
                if include_markdown
                    && path.extension().is_some_and(|ext| ext == "md")
                    && !is_ignored_by_stack(ignore_stack, &path, false)
                {
                    out.push(DiscoveredSkillFile {
                        path,
                        canonical_path: canonical_root.join(&file_name),
                        declared: false,
                    });
                }
            }
            _ => {
                if path.is_dir() {
                    if is_ignored_by_stack(ignore_stack, &path, true) {
                        continue;
                    }
                    let child_canonical = std::fs::canonicalize(&path)
                        .unwrap_or_else(|_| normalize_lexical(&absolute(&path)));
                    if visited.insert(child_canonical.clone()) {
                        discover_skill_files_inner(
                            &path,
                            &child_canonical,
                            depth + 1,
                            mode,
                            ignore_stack,
                            visited,
                            out,
                        );
                    }
                } else if include_markdown
                    && path.is_file()
                    && path.extension().is_some_and(|ext| ext == "md")
                    && !is_ignored_by_stack(ignore_stack, &path, false)
                {
                    let canonical_path = std::fs::canonicalize(&path)
                        .unwrap_or_else(|_| normalize_lexical(&absolute(&path)));
                    out.push(DiscoveredSkillFile {
                        path,
                        canonical_path,
                        declared: false,
                    });
                }
            }
        }
    }

    if pushed_ignore {
        ignore_stack.pop();
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum FrontmatterRoot {
    Mapping(RawFrontmatter),
    Other(serde::de::IgnoredAny),
}

#[derive(Deserialize, Default)]
struct RawFrontmatter {
    #[serde(default, deserialize_with = "deserialize_lossy_string")]
    name: Option<String>,
    #[serde(default, deserialize_with = "deserialize_lossy_string")]
    description: Option<String>,
    #[serde(
        default,
        rename = "disable-model-invocation",
        deserialize_with = "deserialize_lossy_bool"
    )]
    disable_model_invocation: bool,
}

fn deserialize_lossy_string<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct Visitor;
    impl<'de> serde::de::Visitor<'de> for Visitor {
        type Value = Option<String>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("any YAML value")
        }

        fn visit_str<E>(self, value: &str) -> Result<Self::Value, E> {
            Ok(Some(value.to_string()))
        }

        fn visit_string<E>(self, value: String) -> Result<Self::Value, E> {
            Ok(Some(value))
        }

        fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_unit<E>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_none<E>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_some<D2>(self, deserializer: D2) -> Result<Self::Value, D2::Error>
        where
            D2: serde::Deserializer<'de>,
        {
            deserializer.deserialize_any(self)
        }

        fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
        where
            A: serde::de::SeqAccess<'de>,
        {
            while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
            Ok(None)
        }

        fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
        where
            A: serde::de::MapAccess<'de>,
        {
            while map
                .next_entry::<serde::de::IgnoredAny, serde::de::IgnoredAny>()?
                .is_some()
            {}
            Ok(None)
        }
    }
    deserializer.deserialize_any(Visitor)
}

fn deserialize_lossy_bool<'de, D>(deserializer: D) -> Result<bool, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct Visitor;
    impl<'de> serde::de::Visitor<'de> for Visitor {
        type Value = bool;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("any YAML value")
        }

        fn visit_bool<E>(self, value: bool) -> Result<Self::Value, E> {
            Ok(value)
        }

        fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> {
            Ok(false)
        }

        fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
            Ok(false)
        }

        fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
            Ok(false)
        }

        fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
            Ok(false)
        }

        fn visit_unit<E>(self) -> Result<Self::Value, E> {
            Ok(false)
        }

        fn visit_none<E>(self) -> Result<Self::Value, E> {
            Ok(false)
        }

        fn visit_some<D2>(self, deserializer: D2) -> Result<Self::Value, D2::Error>
        where
            D2: serde::Deserializer<'de>,
        {
            deserializer.deserialize_any(self)
        }

        fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
        where
            A: serde::de::SeqAccess<'de>,
        {
            while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
            Ok(false)
        }

        fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
        where
            A: serde::de::MapAccess<'de>,
        {
            while map
                .next_entry::<serde::de::IgnoredAny, serde::de::IgnoredAny>()?
                .is_some()
            {}
            Ok(false)
        }
    }
    deserializer.deserialize_any(Visitor)
}

fn validate_skill_name(name: &str, warnings: &mut Vec<String>) {
    let char_count = name.chars().count();
    if char_count > MAX_NAME_LENGTH {
        warnings.push(format!(
            "name exceeds {MAX_NAME_LENGTH} characters ({char_count})"
        ));
    }
    if name.is_empty()
        || !name
            .chars()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-')
    {
        warnings.push(
            "name contains invalid characters (must be lowercase a-z, 0-9, hyphens only)"
                .to_string(),
        );
    }
    if name.starts_with('-') || name.ends_with('-') {
        warnings.push("name must not start or end with a hyphen".to_string());
    }
    if name.contains("--") {
        warnings.push("name must not contain consecutive hyphens".to_string());
    }
}

fn load_skill(path: &Path, declared: bool) -> ParsedSkillDocument {
    match std::fs::read_to_string(path) {
        Ok(content) => parse_skill_document(path, &content, declared),
        Err(error) => ParsedSkillDocument {
            skill: None,
            warnings: vec![error.to_string()],
        },
    }
}

fn parse_skill_document(path: &Path, content: &str, declared: bool) -> ParsedSkillDocument {
    let document = match parse_frontmatter::<FrontmatterRoot>(content) {
        Ok(document) if document.status != FrontmatterStatus::Unterminated => document,
        Ok(_) if !declared => {
            return ParsedSkillDocument {
                skill: None,
                warnings: Vec::new(),
            };
        }
        Ok(_) => {
            return ParsedSkillDocument {
                skill: None,
                warnings: vec!["unterminated frontmatter".to_string()],
            };
        }
        Err(_) if !declared => {
            return ParsedSkillDocument {
                skill: None,
                warnings: Vec::new(),
            };
        }
        Err(error) => {
            return ParsedSkillDocument {
                skill: None,
                warnings: vec![error.to_string()],
            };
        }
    };
    let frontmatter = match document.frontmatter {
        Some(FrontmatterRoot::Mapping(mapping)) => mapping,
        _ => RawFrontmatter::default(),
    };
    let description = frontmatter
        .description
        .filter(|value| !value.trim().is_empty());
    if !declared && description.is_none() {
        return ParsedSkillDocument {
            skill: None,
            warnings: Vec::new(),
        };
    }

    let mut warnings = Vec::new();
    match &description {
        None => warnings.push("description is required".to_string()),
        Some(value) => {
            let char_count = value.chars().count();
            if char_count > MAX_DESCRIPTION_LENGTH {
                warnings.push(format!(
                    "description exceeds {MAX_DESCRIPTION_LENGTH} characters ({char_count})"
                ));
            }
        }
    }

    let parent_name = path
        .parent()
        .and_then(Path::file_name)
        .and_then(|value| value.to_str())
        .unwrap_or("skill");
    let name = frontmatter
        .name
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| parent_name.to_string());
    validate_skill_name(&name, &mut warnings);

    let Some(description) = description else {
        return ParsedSkillDocument {
            skill: None,
            warnings,
        };
    };

    ParsedSkillDocument {
        skill: Some(
            SkillInfo::from_file(
                name,
                description,
                normalize_lexical(&absolute(path)),
                document.body.trim(),
            )
            .with_disable_model_invocation(frontmatter.disable_model_invocation),
        ),
        warnings,
    }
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
        let Some(path) = skill.file_path() else {
            continue;
        };
        let entry = format!(
            "  <skill>\n    <name>{}</name>\n    <description>{}</description>\n    <location>{}</location>\n  </skill>\n",
            escape_xml(&skill.name),
            escape_xml(&skill.description),
            escape_xml(&path.to_string_lossy())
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
        let parsed = parse_skill_document(
            Path::new("/skills/demo/SKILL.md"),
            "\u{feff}---\r\nname: demo\r\ndescription: Demo skill\r\n---\r\n\r\nUse it.\r\n",
            true,
        );
        assert!(parsed.warnings.is_empty());
        let skill = parsed.skill.unwrap();
        assert_eq!(skill.name, "demo");
        assert_eq!(skill.description, "Demo skill");
        assert_eq!(skill.content, "Use it.");
    }

    #[test]
    fn frontmatter_validation_warns_and_loads_like_legacy_pi() {
        let long_name = "a".repeat(65);
        let parsed = parse_skill_document(
            Path::new("/skills/valid-parent/SKILL.md"),
            &format!("---\nname: {long_name}\ndescription: Valid\n---\nbody"),
            true,
        );
        assert_eq!(parsed.skill.as_ref().unwrap().name, long_name);
        assert!(
            parsed
                .warnings
                .iter()
                .any(|w| w.contains("exceeds 64 characters (65)"))
        );

        let invalid = parse_skill_document(
            Path::new("/skills/valid-parent/SKILL.md"),
            "---\nname: -Bad--Name_1-\ndescription: Valid\n---\nbody",
            true,
        );
        assert_eq!(invalid.skill.as_ref().unwrap().name, "-Bad--Name_1-");
        assert!(
            invalid
                .warnings
                .iter()
                .any(|w| w.contains("invalid characters"))
        );
        assert!(
            invalid
                .warnings
                .iter()
                .any(|w| w.contains("start or end with a hyphen"))
        );
        assert!(
            invalid
                .warnings
                .iter()
                .any(|w| w.contains("consecutive hyphens"))
        );

        // Empty name falls back to parent directory name.
        let empty_name = parse_skill_document(
            Path::new("/skills/fallback-dir/SKILL.md"),
            "---\nname: \"\"\ndescription: Valid\n---\nbody",
            true,
        );
        assert!(empty_name.warnings.is_empty());
        assert_eq!(empty_name.skill.as_ref().unwrap().name, "fallback-dir");

        // Multi-byte UTF-8 description <= 1024 chars (3000+ bytes) loads cleanly without warning.
        let cjk_ok = "技".repeat(1024);
        let parsed_cjk_ok = parse_skill_document(
            Path::new("/skills/cjk-ok/SKILL.md"),
            &format!("---\nname: cjk-ok\ndescription: {cjk_ok}\n---\nbody"),
            true,
        );
        assert!(parsed_cjk_ok.warnings.is_empty());
        assert!(parsed_cjk_ok.skill.is_some());

        // Description > 1024 chars warns AND still loads.
        let cjk_long = "技".repeat(1025);
        let parsed_cjk_long = parse_skill_document(
            Path::new("/skills/cjk-long/SKILL.md"),
            &format!("---\nname: cjk-long\ndescription: {cjk_long}\n---\nbody"),
            true,
        );
        assert!(parsed_cjk_long.skill.is_some());
        assert!(
            parsed_cjk_long
                .warnings
                .iter()
                .any(|w| w.contains("exceeds 1024 characters (1025)"))
        );

        // Non-string name & non-bool disable-model-invocation fall back loosely instead of failing YAML decode.
        let loose = parse_skill_document(
            Path::new("/skills/loose-parent/SKILL.md"),
            "---\nname: 123\ndescription: Valid\ndisable-model-invocation: \"yes\"\nmetadata:\n  nested: [1, 2]\n---\nbody",
            true,
        );
        assert!(loose.warnings.is_empty());
        let skill = loose.skill.unwrap();
        assert_eq!(skill.name, "loose-parent");
        assert!(!skill.disable_model_invocation);
    }

    #[tokio::test]
    async fn command_registry_expands_explicit_skill_invocation() {
        #[derive(Default)]
        struct Observer(std::sync::Mutex<Vec<PathBuf>>);
        impl SkillActivityObserver for Observer {
            fn used(&self, skill: &SkillInfo) {
                if let Some(path) = skill.file_path() {
                    self.0.lock().unwrap().push(path.to_path_buf());
                }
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
                SkillsPlugin::from_skills([SkillInfo::from_file(
                    "grill-me",
                    "Interview the user",
                    path.clone(),
                    "# Instructions\nAsk questions.",
                )
                .with_disable_model_invocation(true)])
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
        let skill = SkillInfo::from_file(
            "catalog-only",
            "Visible to the model",
            "/catalog-only/SKILL.md",
            "Use this skill when relevant.",
        );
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
        let skill = SkillInfo::from_file(
            "inspect",
            "Inspect things",
            "/project/.pi/skills/inspect/SKILL.md",
            "Use inspection tools.",
        );

        assert_eq!(
            render_skill_invocation(&skill, "Check errors."),
            "<skill name=\"inspect\" location=\"/project/.pi/skills/inspect/SKILL.md\">\nReferences are relative to /project/.pi/skills/inspect.\n\nUse inspection tools.\n</skill>\n\nCheck errors."
        );

        let backslash_skill = SkillInfo::from_file(
            "inspect",
            "Inspect things",
            r"/project/.pi/skills/inspect\v1/SKILL.md",
            "Use inspection tools.",
        );
        let rendered = render_skill_invocation(&backslash_skill, "");
        assert!(rendered.contains(r#"location="/project/.pi/skills/inspect\v1/SKILL.md""#));
        assert!(rendered.contains(r"References are relative to /project/.pi/skills/inspect\v1."));
    }

    #[test]
    fn skill_commands_use_registry_duplicate_checks() {
        let skill = SkillInfo::from_file("same", "duplicate fixture", "/same/SKILL.md", "body");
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
            SkillInfo::from_file(
                "visible",
                "visible description",
                "/visible/SKILL.md",
                "visible content",
            ),
            SkillInfo::from_file(
                "hidden",
                "hidden description",
                "/hidden/SKILL.md",
                "hidden content",
            )
            .with_disable_model_invocation(true),
        ]);
        let (_, signal) = AbortHandle::new();
        let patch = plugin
            .before_agent_start(
                AgentPluginContext::unavailable_for_testing(
                    PluginId::new("skills"),
                    RunId::new("run"),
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
        let plugin = SkillsPlugin::from_skills([SkillInfo::from_file(
            "inspect",
            "Inspect things",
            "/skills/inspect/SKILL.md",
            "body",
        )]);
        let (_, signal) = AbortHandle::new();
        let patch = plugin
            .before_agent_start(
                AgentPluginContext::unavailable_for_testing(
                    PluginId::new("skills"),
                    RunId::new("run"),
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
                SkillInfo::from_file(
                    "a&b",
                    "Use <this> & \"that\" 'now'",
                    "/skills/<bad>&\"quoted\"/SKILL.md",
                    "first",
                ),
                SkillInfo::from_file(
                    "hidden",
                    "must not be rendered",
                    "/hidden/SKILL.md",
                    "hidden",
                )
                .with_disable_model_invocation(true),
                SkillInfo::from_file("second", "second", "/second/SKILL.md", "second"),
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
            SkillInfo::from_file(
                "shared",
                "inherited shared",
                "/inherited/shared/SKILL.md",
                "inherited",
            ),
            SkillInfo::from_file("global", "global", "/inherited/global/SKILL.md", "global"),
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

    #[allow(clippy::too_many_arguments)]
    fn test_skill_roots_with_home(
        cwd: &Path,
        agent_dir: &Path,
        project_extra: &[PathBuf],
        user_extra: &[PathBuf],
        extra: &[PathBuf],
        defaults: bool,
        project_trusted: bool,
        home: Option<&Path>,
    ) -> Vec<PathBuf> {
        let mut options = SkillLoaderOptions::new(cwd, agent_dir);
        options.project_additional_paths = project_extra.to_vec();
        options.user_additional_paths = user_extra.to_vec();
        options.additional_paths = extra.to_vec();
        options.include_defaults = defaults;
        options.project_trusted = project_trusted;
        resolve_skill_entries_with_home(&options, home)
            .into_iter()
            .map(|entry| entry.path)
            .collect()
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

        let (skills, diagnostics) = load_skill_roots(test_skill_roots_with_home(
            &cwd,
            &agent_dir,
            &[],
            &[],
            &[],
            true,
            true,
            None,
        ));

        assert_eq!(skills.len(), 1);
        assert_eq!(
            skills[0].file_path(),
            Some(cwd.join(".pi/skills/b/SKILL.md").as_path())
        );
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].kind, SkillDiagnosticKind::Collision);
        assert_eq!(
            diagnostics[0].collision,
            Some(SkillCollision {
                name: "same".to_string(),
                winner_path: cwd.join(".pi/skills/b/SKILL.md"),
            })
        );
    }

    #[test]
    fn default_roots_preserve_legacy_pi_tier_order_with_user_agents_in_user_auto() {
        let directory = tempfile::tempdir().unwrap();
        let repo = directory.path().join("repo");
        let cwd = repo.join("packages/app");
        let agent_dir = directory.path().join("agent");
        let home = directory.path().join("home");
        let project_extra = vec![repo.join("domain-project-skills")];
        let user_extra = vec![agent_dir.join("managed/skills")];
        let extra = vec![PathBuf::from("configured-skills")];
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(&cwd).unwrap();

        let resolved = test_skill_roots_with_home(
            &cwd,
            &agent_dir,
            &project_extra,
            &user_extra,
            &extra,
            true,
            true,
            Some(&home),
        );
        assert_eq!(
            resolved,
            vec![
                cwd.join(".pi/skills"),
                repo.join("domain-project-skills"),
                cwd.join(".agents/skills"),
                repo.join("packages/.agents/skills"),
                repo.join(".agents/skills"),
                agent_dir.join("skills"),
                agent_dir.join("managed/skills"),
                home.join(".agents/skills"),
                cwd.join("configured-skills"),
            ]
        );
        let untrusted_resolved = test_skill_roots_with_home(
            &cwd,
            &agent_dir,
            &project_extra,
            &user_extra,
            &extra,
            true,
            false,
            Some(&home),
        );
        assert_eq!(
            untrusted_resolved,
            vec![
                agent_dir.join("skills"),
                agent_dir.join("managed/skills"),
                home.join(".agents/skills"),
                cwd.join("configured-skills"),
            ]
        );
        assert_eq!(
            test_skill_roots_with_home(
                &cwd,
                &agent_dir,
                &[],
                &[],
                &extra,
                false,
                true,
                Some(&home)
            ),
            vec![cwd.join("configured-skills")]
        );
        assert_eq!(
            test_skill_roots_with_home(&cwd, &agent_dir, &[], &[], &[], true, false, None),
            vec![agent_dir.join("skills")]
        );
        assert_eq!(
            test_skill_roots_with_home(
                &cwd,
                &agent_dir,
                &[],
                &[],
                &[],
                true,
                false,
                Some(Path::new("home")),
            ),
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

        let trusted_roots =
            test_skill_roots_with_home(&home, &agent_dir, &[], &[], &[], true, true, Some(&home));
        assert_eq!(
            trusted_roots
                .iter()
                .filter(|root| **root == user_root)
                .count(),
            1
        );
        assert_eq!(trusted_roots.last(), Some(&user_root));
        let untrusted_roots =
            test_skill_roots_with_home(&home, &agent_dir, &[], &[], &[], true, false, Some(&home));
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
                test_skill_roots_with_home(
                    &home,
                    &agent_dir,
                    &[],
                    &[],
                    &[],
                    false,
                    trusted,
                    Some(&home),
                )
                .is_empty()
            );
            // Explicitly supplied paths remain available even when defaults are disabled.
            assert_eq!(
                test_skill_roots_with_home(
                    &home,
                    &agent_dir,
                    &[],
                    &[],
                    std::slice::from_ref(&user_root),
                    false,
                    trusted,
                    Some(&home),
                ),
                vec![user_root.clone()]
            );
        }
    }

    #[test]
    fn user_agents_default_beats_fallback_paths_and_deduplicates_symlinks() {
        let directory = tempfile::tempdir().unwrap();
        let cwd = directory.path().join("project");
        let agent_dir = directory.path().join("agent");
        let home = directory.path().join("home");
        let user_root = home.join(".agents/skills");
        let fallback_first = directory.path().join("cli-first");
        let fallback_second = directory.path().join("cli-second");
        for root in [&user_root, &fallback_first, &fallback_second] {
            std::fs::create_dir_all(root.join("shared")).unwrap();
            std::fs::write(
                root.join("shared/SKILL.md"),
                "---\nname: shared\ndescription: Shared skill\n---\nbody",
            )
            .unwrap();
        }
        std::fs::create_dir_all(fallback_first.join("cli-only")).unwrap();
        std::fs::write(
            fallback_first.join("cli-only/SKILL.md"),
            "---\nname: cli-only\ndescription: Unique CLI skill\n---\nbody",
        )
        .unwrap();

        let mut options = SkillLoaderOptions::new(&cwd, &agent_dir);
        options.project_trusted = false;
        options.fallback_paths = vec![fallback_first.clone(), fallback_second.clone()];
        let entries = resolve_skill_entries_with_home(&options, Some(&home));
        let (skills, diagnostics, _) = load_skill_entries(&entries);

        let shared = skills.iter().find(|s| s.name == "shared").unwrap();
        assert_eq!(
            shared.file_path(),
            Some(user_root.join("shared/SKILL.md").as_path())
        );
        assert!(skills.iter().any(|s| s.name == "cli-only"));
        let collisions: Vec<_> = diagnostics
            .iter()
            .filter(|d| d.kind == SkillDiagnosticKind::Collision)
            .collect();
        assert_eq!(collisions.len(), 2);
        assert_eq!(collisions[0].path, fallback_first.join("shared/SKILL.md"));
        assert_eq!(collisions[1].path, fallback_second.join("shared/SKILL.md"));
        for collision in collisions {
            assert_eq!(
                collision.collision,
                Some(SkillCollision {
                    name: "shared".to_string(),
                    winner_path: user_root.join("shared/SKILL.md"),
                })
            );
        }

        // With defaults disabled, fallback paths remain available and first CLI path beats second.
        options.include_defaults = false;
        let no_defaults_entries = resolve_skill_entries_with_home(&options, Some(&home));
        let (no_defaults_skills, no_defaults_diags, _) = load_skill_entries(&no_defaults_entries);
        let shared = no_defaults_skills
            .iter()
            .find(|s| s.name == "shared")
            .unwrap();
        assert_eq!(
            shared.file_path(),
            Some(fallback_first.join("shared/SKILL.md").as_path())
        );
        assert_eq!(no_defaults_diags.len(), 1);
        assert_eq!(
            no_defaults_diags[0].collision.as_ref().unwrap().winner_path,
            fallback_first.join("shared/SKILL.md")
        );

        #[cfg(unix)]
        {
            let alias = directory.path().join("user-alias");
            std::os::unix::fs::symlink(&user_root, &alias).unwrap();
            let mut symlink_options = SkillLoaderOptions::new(&cwd, &agent_dir);
            symlink_options.project_trusted = false;
            symlink_options.fallback_paths = vec![alias];
            let entries = resolve_skill_entries_with_home(&symlink_options, Some(&home));
            let (skills, diagnostics, _) = load_skill_entries(&entries);
            assert_eq!(skills.len(), 1);
            assert_eq!(
                skills[0].file_path(),
                Some(user_root.join("shared/SKILL.md").as_path())
            );
            assert!(diagnostics.is_empty());
        }
    }

    #[test]
    fn ignore_files_agents_mode_override_patterns_and_missing_cli_paths() {
        let directory = tempfile::tempdir().unwrap();
        let cwd = directory.path().join("project");
        let agent_dir = directory.path().join("agent");

        // 1. .gitignore / .ignore / .fdignore support, including ignored SKILL.md falling through.
        let root = directory.path().join("ignored-root");
        std::fs::create_dir_all(root.join("skipped-dir/child")).unwrap();
        std::fs::create_dir_all(root.join("kept-dir")).unwrap();
        std::fs::create_dir_all(root.join("ignored-root-skill/fallback-child")).unwrap();
        std::fs::write(root.join(".gitignore"), "skipped-dir/\n").unwrap();
        std::fs::write(root.join(".fdignore"), "ignored-file.md\n").unwrap();
        std::fs::write(root.join("ignored-root-skill/.ignore"), "/SKILL.md\n").unwrap();
        std::fs::write(
            root.join("skipped-dir/child/SKILL.md"),
            "---\nname: skipped\ndescription: Skipped\n---\nbody",
        )
        .unwrap();
        std::fs::write(
            root.join("ignored-file.md"),
            "---\nname: ignored-file\ndescription: Ignored\n---\nbody",
        )
        .unwrap();
        std::fs::write(
            root.join("kept-dir/SKILL.md"),
            "---\nname: kept\ndescription: Kept\n---\nbody",
        )
        .unwrap();
        std::fs::write(
            root.join("ignored-root-skill/SKILL.md"),
            "---\nname: root-ignored\ndescription: Should be ignored\n---\nbody",
        )
        .unwrap();
        std::fs::write(
            root.join("ignored-root-skill/fallback-child/SKILL.md"),
            "---\nname: fallback-child\ndescription: Discovered when parent SKILL.md is ignored\n---\nbody",
        )
        .unwrap();

        let (skills, diagnostics, _) =
            load_skill_entries(&[SkillPathEntry::new(&root).with_mode(SkillDiscoveryMode::Pi)]);
        assert!(diagnostics.is_empty());
        let mut names: Vec<&str> = skills.iter().map(|s| s.name.as_str()).collect();
        names.sort_unstable();
        assert_eq!(names, vec!["fallback-child", "kept"]);

        // 2. SkillDiscoveryMode::Agents skips root .md and loads nested .md with description.
        let agents_root = directory.path().join("agents-skills");
        std::fs::create_dir_all(agents_root.join("nested")).unwrap();
        std::fs::write(
            agents_root.join("root-loose.md"),
            "---\nname: root-loose\ndescription: Ignored in agents mode\n---\nbody",
        )
        .unwrap();
        std::fs::write(
            agents_root.join("nested/sub-skill.md"),
            "---\nname: sub-skill\ndescription: Loaded in agents mode\n---\nbody",
        )
        .unwrap();
        std::fs::write(agents_root.join("nested/notes.md"), "# Just notes").unwrap();
        let (agents_skills, agents_diags, _) =
            load_skill_entries(&[
                SkillPathEntry::new(&agents_root).with_mode(SkillDiscoveryMode::Agents)
            ]);
        assert!(agents_diags.is_empty());
        assert_eq!(
            agents_skills
                .iter()
                .map(|s| s.name.as_str())
                .collect::<Vec<_>>(),
            vec!["sub-skill"]
        );

        // 3. settings.skills +/-/! overrides on auto roots + missing/non-markdown CLI path diagnostics.
        std::fs::create_dir_all(cwd.join(".pi/skills/keep")).unwrap();
        std::fs::create_dir_all(cwd.join(".pi/skills/drop")).unwrap();
        std::fs::write(
            cwd.join(".pi/skills/keep/SKILL.md"),
            "---\nname: keep\ndescription: Keep\n---\nbody",
        )
        .unwrap();
        std::fs::write(
            cwd.join(".pi/skills/drop/SKILL.md"),
            "---\nname: drop\ndescription: Drop\n---\nbody",
        )
        .unwrap();
        let non_md = directory.path().join("notes.txt");
        std::fs::write(&non_md, "not markdown").unwrap();
        let missing = directory.path().join("does-not-exist");

        let mut options = SkillLoaderOptions::new(&cwd, &agent_dir);
        options.default_override_patterns = SkillOverridePatterns {
            project_base: Some(cwd.join(".pi")),
            project_patterns: vec!["-skills/drop".into()],
            user_base: None,
            user_patterns: Vec::new(),
        };
        options.fallback_paths = vec![missing.clone(), non_md.clone()];
        let entries = resolve_skill_entries_with_home(&options, None);
        let (loaded, diags, _) = load_skill_entries(&entries);
        assert_eq!(
            loaded.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
            vec!["keep"]
        );
        assert!(
            diags
                .iter()
                .any(|d| d.path == missing && d.message == "skill path does not exist")
        );
        assert!(
            diags
                .iter()
                .any(|d| d.path == non_md && d.message == "skill path is not a markdown file")
        );
    }

    #[test]
    fn sourced_loader_preserves_caller_provenance_on_skills_and_diagnostics() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("user");
        std::fs::create_dir_all(root.join("a-example")).unwrap();
        std::fs::create_dir_all(root.join("b-duplicate")).unwrap();
        std::fs::create_dir_all(root.join("broken")).unwrap();
        std::fs::write(
            root.join("a-example/SKILL.md"),
            "---\nname: example\ndescription: Example\n---\nbody",
        )
        .unwrap();
        std::fs::write(
            root.join("b-duplicate/SKILL.md"),
            "---\nname: example\ndescription: Duplicate\n---\nbody",
        )
        .unwrap();
        std::fs::write(root.join("broken/SKILL.md"), "---\nname: broken\n---\nbody").unwrap();

        let catalog = load_sourced_skills([SkillSourceInput {
            path: root.clone(),
            source: ("user".to_string(), 7_u32),
        }]);

        assert_eq!(catalog.skills.len(), 1);
        assert_eq!(catalog.skills[0].skill.name, "example");
        assert_eq!(catalog.skills[0].source, ("user".to_string(), 7));
        assert_eq!(catalog.diagnostics.len(), 2);
        assert!(
            catalog
                .diagnostics
                .iter()
                .all(|diag| diag.source == ("user".to_string(), 7))
        );
        let collision = catalog
            .diagnostics
            .iter()
            .find(|diag| diag.kind == SkillDiagnosticKind::Collision)
            .unwrap();
        assert_eq!(
            collision.collision,
            Some(SkillCollision {
                name: "example".to_string(),
                winner_path: root.join("a-example/SKILL.md"),
            })
        );
        assert!(
            catalog
                .diagnostics
                .iter()
                .any(|diag| diag.kind == SkillDiagnosticKind::Warning
                    && diag.message.contains("description"))
        );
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
            plugin.skills()[0].file_path(),
            Some(linked.join("example/SKILL.md").as_path())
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
        let (skills, diagnostics) = load_skill_roots(test_skill_roots_with_home(
            &cwd,
            &agent_dir,
            &[],
            &[],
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
    fn domain_contributed_project_and_user_roots_respect_trust_and_scope() {
        let directory = tempfile::tempdir().unwrap();
        let repo = directory.path().join("repo");
        let cwd = repo.join("packages/app");
        let agent_dir = directory.path().join("agent");
        let project_root = repo.join("domain-project-skills");
        let user_root = agent_dir.join("domain-user-skills");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::create_dir_all(project_root.join("release")).unwrap();
        std::fs::create_dir_all(user_root.join("shared")).unwrap();
        std::fs::write(
            project_root.join("release/SKILL.md"),
            "---\nname: release\ndescription: release this repository\n---\nbody",
        )
        .unwrap();
        std::fs::write(
            user_root.join("shared/SKILL.md"),
            "---\nname: shared\ndescription: user domain skill\n---\nbody",
        )
        .unwrap();

        // Untrusted project: project_additional_paths are skipped, user_additional_paths still load.
        let mut untrusted = SkillLoaderOptions::new(&cwd, &agent_dir);
        untrusted.project_trusted = false;
        untrusted
            .project_additional_paths
            .push(project_root.clone());
        untrusted.user_additional_paths.push(user_root.clone());
        let untrusted_catalog = SkillCatalog::load(&untrusted);
        assert!(
            !untrusted_catalog
                .skills()
                .iter()
                .any(|skill| skill.name == "release")
        );
        let shared = untrusted_catalog
            .skills()
            .iter()
            .find(|skill| skill.name == "shared")
            .unwrap();
        assert_eq!(
            untrusted_catalog
                .command_sources
                .get(shared.file_path().unwrap())
                .unwrap()
                .scope,
            pi_plugin::CommandSourceScope::User
        );

        // Trusted project: both load with accurate Project and User scopes even from a nested cwd.
        let mut trusted = untrusted;
        trusted.project_trusted = true;
        let trusted_catalog = SkillCatalog::load(&trusted);
        let release = trusted_catalog
            .skills()
            .iter()
            .find(|skill| skill.name == "release")
            .unwrap();
        assert_eq!(
            trusted_catalog
                .command_sources
                .get(release.file_path().unwrap())
                .unwrap()
                .scope,
            pi_plugin::CommandSourceScope::Project
        );
    }

    #[test]
    fn default_skills_loader_stays_domain_neutral_without_custom_repo_roots() {
        let directory = tempfile::tempdir().unwrap();
        let repo = directory.path().join("repo");
        let cwd = repo.join("packages/app");
        let agent_dir = directory.path().join("agent");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::create_dir_all(repo.join(".custom-domain/skills/release")).unwrap();
        std::fs::write(
            repo.join(".custom-domain/skills/release/SKILL.md"),
            "---\nname: release\ndescription: release\n---\nbody",
        )
        .unwrap();

        let plugin = SkillsPlugin::load(SkillLoaderOptions::new(&cwd, &agent_dir));
        assert!(!plugin.skills().iter().any(|skill| skill.name == "release"));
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
            .provider(ScriptedProviderPlugin::scripted([]))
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
