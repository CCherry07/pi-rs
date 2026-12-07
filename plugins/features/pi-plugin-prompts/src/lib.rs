#![forbid(unsafe_code)]

mod patterns;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use pi_core::PluginId;
use pi_plugin::{
    Command, CommandContext, CommandError, CommandOutcome, CommandSpec, Plugin, RegisterContext,
};
use pi_utils::{frontmatter::parse_frontmatter, path::absolute_from_current_dir as absolute};
use serde::{Deserialize, Serialize};

pub use patterns::{has_glob_pattern, is_override_pattern, is_pattern, split_patterns};
use patterns::{is_enabled_by_overrides, is_enabled_by_patterns, normalize_lexical};

const CONFIG_DIR_NAME: &str = ".pi";

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PromptOverridePatterns {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_base: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub project_patterns: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_base: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub user_patterns: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PromptPathEntry {
    pub path: PathBuf,
    pub kind: PromptTemplateSourceKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_info: Option<pi_plugin::CommandSourceInfo>,
    #[serde(default)]
    pub report_missing: bool,
    #[serde(default)]
    pub recursive: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub patterns: Vec<String>,
    #[serde(default)]
    pub overrides_only: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pattern_base_dir: Option<PathBuf>,
}

impl PromptPathEntry {
    pub fn new(path: impl Into<PathBuf>, kind: PromptTemplateSourceKind) -> Self {
        Self {
            path: path.into(),
            kind,
            source_info: None,
            report_missing: false,
            recursive: false,
            patterns: Vec::new(),
            overrides_only: false,
            pattern_base_dir: None,
        }
    }

    pub fn with_source_info(mut self, source_info: pi_plugin::CommandSourceInfo) -> Self {
        self.source_info = Some(source_info);
        self
    }

    pub fn report_missing(mut self, report_missing: bool) -> Self {
        self.report_missing = report_missing;
        self
    }

    pub fn recursive(mut self, recursive: bool) -> Self {
        self.recursive = recursive;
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
pub struct PromptTemplateLoaderOptions {
    pub cwd: PathBuf,
    pub agent_dir: PathBuf,
    pub additional_paths: Vec<PathBuf>,
    #[serde(default)]
    pub sourced_paths: Vec<PromptPathEntry>,
    #[serde(default)]
    pub default_override_patterns: PromptOverridePatterns,
    pub include_defaults: bool,
    #[serde(default = "default_project_trusted")]
    pub project_trusted: bool,
}

fn default_project_trusted() -> bool {
    true
}

impl PromptTemplateLoaderOptions {
    pub fn new(cwd: impl Into<PathBuf>, agent_dir: impl Into<PathBuf>) -> Self {
        Self {
            cwd: cwd.into(),
            agent_dir: agent_dir.into(),
            additional_paths: Vec::new(),
            sourced_paths: Vec::new(),
            default_override_patterns: PromptOverridePatterns::default(),
            include_defaults: true,
            project_trusted: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptTemplateSourceKind {
    Project,
    User,
    Additional,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PromptTemplateSource {
    pub kind: PromptTemplateSourceKind,
    pub root: PathBuf,
}

/// Provenance of a [`PromptTemplate`] definition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PromptTemplateOrigin {
    /// Pure in-memory prompt template without any local filesystem path.
    Inline,
    /// Local prompt template loaded from a markdown file.
    File {
        path: PathBuf,
        source: PromptTemplateSource,
    },
}

impl PromptTemplateOrigin {
    pub fn is_inline(&self) -> bool {
        matches!(self, Self::Inline)
    }

    pub fn file_path(&self) -> Option<&Path> {
        match self {
            Self::Inline => None,
            Self::File { path, .. } => Some(path.as_path()),
        }
    }

    pub fn source(&self) -> Option<&PromptTemplateSource> {
        match self {
            Self::Inline => None,
            Self::File { source, .. } => Some(source),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PromptTemplate {
    pub name: String,
    pub description: String,
    pub argument_hint: Option<String>,
    pub content: String,
    pub origin: PromptTemplateOrigin,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_info: Option<pi_plugin::CommandSourceInfo>,
}

impl PromptTemplate {
    /// Constructs a pure in-memory prompt template without any local filesystem path.
    pub fn inline(
        name: impl Into<String>,
        description: impl Into<String>,
        content: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            argument_hint: None,
            content: content.into(),
            origin: PromptTemplateOrigin::Inline,
            source_info: None,
        }
    }

    /// Constructs a file-backed prompt template definition.
    pub fn from_file(
        name: impl Into<String>,
        description: impl Into<String>,
        file_path: impl Into<PathBuf>,
        source: PromptTemplateSource,
        content: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            argument_hint: None,
            content: content.into(),
            origin: PromptTemplateOrigin::File {
                path: file_path.into(),
                source,
            },
            source_info: None,
        }
    }

    pub fn with_argument_hint(mut self, argument_hint: impl Into<String>) -> Self {
        self.argument_hint = Some(argument_hint.into());
        self
    }

    pub fn with_source_info(mut self, source_info: pi_plugin::CommandSourceInfo) -> Self {
        self.source_info = Some(source_info);
        self
    }

    pub fn is_inline(&self) -> bool {
        self.origin.is_inline()
    }

    pub fn file_path(&self) -> Option<&Path> {
        self.origin.file_path()
    }

    pub fn source(&self) -> Option<&PromptTemplateSource> {
        self.origin.source()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptTemplateDiagnosticCode {
    MissingPath,
    FileInfoFailed,
    ListFailed,
    ReadFailed,
    ParseFailed,
    Collision,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PromptTemplateDiagnostic {
    pub code: PromptTemplateDiagnosticCode,
    pub message: String,
    pub path: PathBuf,
    pub source: PromptTemplateSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub winner_path: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptTemplateSourceInput<T> {
    pub path: PathBuf,
    pub source: T,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourcedPromptTemplate<T> {
    pub prompt_template: PromptTemplate,
    pub source: T,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourcedPromptTemplateDiagnostic<T> {
    pub diagnostic: PromptTemplateDiagnostic,
    pub source: T,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourcedPromptTemplateCatalog<T> {
    pub prompt_templates: Vec<SourcedPromptTemplate<T>>,
    pub diagnostics: Vec<SourcedPromptTemplateDiagnostic<T>>,
}

/// Loads source-tagged paths without interpreting or normalizing the caller's
/// provenance value. The same value is attached to successes and diagnostics.
pub fn load_sourced_prompt_templates<T: Clone>(
    inputs: impl IntoIterator<Item = PromptTemplateSourceInput<T>>,
) -> SourcedPromptTemplateCatalog<T> {
    let mut prompt_templates = Vec::new();
    let mut diagnostics = Vec::new();
    for input in inputs {
        let loader_source = PromptTemplateSource {
            kind: PromptTemplateSourceKind::Additional,
            root: absolute(&input.path),
        };
        let (loaded, loaded_diagnostics) = load_path(&input.path, &loader_source);
        prompt_templates.extend(
            loaded
                .into_iter()
                .map(|prompt_template| SourcedPromptTemplate {
                    prompt_template,
                    source: input.source.clone(),
                }),
        );
        diagnostics.extend(loaded_diagnostics.into_iter().map(|diagnostic| {
            SourcedPromptTemplateDiagnostic {
                diagnostic,
                source: input.source.clone(),
            }
        }));
    }
    SourcedPromptTemplateCatalog {
        prompt_templates,
        diagnostics,
    }
}

/// Generation-local prompt-template catalog and slash-command owner.
pub struct PromptTemplatesPlugin {
    templates: Vec<PromptTemplate>,
    diagnostics: Vec<PromptTemplateDiagnostic>,
}

impl PromptTemplatesPlugin {
    pub fn new(options: PromptTemplateLoaderOptions) -> Self {
        Self::load(options)
    }

    pub fn load(options: PromptTemplateLoaderOptions) -> Self {
        let cwd = normalize_lexical(&absolute(&options.cwd));
        let agent_dir = normalize_lexical(&absolute(&options.agent_dir));
        let mut entries = Vec::new();
        if options.include_defaults {
            if options.project_trusted {
                let project_base = options
                    .default_override_patterns
                    .project_base
                    .clone()
                    .unwrap_or_else(|| cwd.join(CONFIG_DIR_NAME));
                entries.push(
                    PromptPathEntry::new(
                        cwd.join(CONFIG_DIR_NAME).join("prompts"),
                        PromptTemplateSourceKind::Project,
                    )
                    .with_patterns(
                        options.default_override_patterns.project_patterns.clone(),
                        project_base,
                    )
                    .overrides_only(true),
                );
            }
            let user_base = options
                .default_override_patterns
                .user_base
                .clone()
                .unwrap_or_else(|| agent_dir.clone());
            entries.push(
                PromptPathEntry::new(agent_dir.join("prompts"), PromptTemplateSourceKind::User)
                    .with_patterns(
                        options.default_override_patterns.user_patterns.clone(),
                        user_base,
                    )
                    .overrides_only(true),
            );
        }
        entries.extend(options.sourced_paths.into_iter().map(|mut entry| {
            entry.path = resolve_against_cwd(&entry.path, &cwd);
            if let Some(base) = &entry.pattern_base_dir {
                entry.pattern_base_dir = Some(resolve_against_cwd(base, &cwd));
            }
            entry
        }));
        entries.extend(options.additional_paths.into_iter().map(|path| {
            PromptPathEntry::new(
                resolve_against_cwd(&path, &cwd),
                PromptTemplateSourceKind::Additional,
            )
        }));

        let mut templates = Vec::new();
        let mut diagnostics = Vec::new();
        let mut names = HashMap::<String, PathBuf>::new();
        let mut loaded_paths = HashSet::<PathBuf>::new();
        let mut disabled_auto_paths = HashSet::<PathBuf>::new();

        for entry in entries {
            let source = PromptTemplateSource {
                kind: entry.kind,
                root: normalize_lexical(&absolute(&entry.path)),
            };
            let (loaded, mut loaded_diagnostics) =
                load_entry(&entry, &source, &loaded_paths, &mut disabled_auto_paths);
            diagnostics.append(&mut loaded_diagnostics);
            for template in loaded {
                let Some(file_path) = template.file_path().map(Path::to_path_buf) else {
                    templates.push(template);
                    continue;
                };
                let path_key = normalize_lexical(&file_path);
                if !loaded_paths.insert(path_key) {
                    continue;
                }
                if let Some(winner) = names.get(&template.name) {
                    diagnostics.push(PromptTemplateDiagnostic {
                        code: PromptTemplateDiagnosticCode::Collision,
                        message: format!(
                            "name {:?} collision; winner: {}",
                            template.name,
                            winner.display()
                        ),
                        path: file_path,
                        source: template.source().cloned().unwrap_or_else(|| source.clone()),
                        winner_path: Some(winner.clone()),
                    });
                } else {
                    names.insert(template.name.clone(), file_path);
                    templates.push(template);
                }
            }
        }
        Self {
            templates,
            diagnostics,
        }
    }

    pub fn from_templates(templates: impl IntoIterator<Item = PromptTemplate>) -> Self {
        Self {
            templates: templates.into_iter().collect(),
            diagnostics: Vec::new(),
        }
    }

    pub fn templates(&self) -> &[PromptTemplate] {
        &self.templates
    }

    pub fn diagnostics(&self) -> &[PromptTemplateDiagnostic] {
        &self.diagnostics
    }
}

struct PromptTemplateCommand {
    template: PromptTemplate,
}

#[async_trait]
impl Command for PromptTemplateCommand {
    fn spec(&self) -> CommandSpec {
        CommandSpec {
            name: self.template.name.clone(),
            description: self.template.description.clone(),
            argument_hint: self.template.argument_hint.clone(),
        }
    }

    fn metadata(&self) -> Option<pi_plugin::CommandMetadata> {
        if let Some(source_info) = &self.template.source_info {
            return Some(pi_plugin::CommandMetadata {
                source: pi_plugin::CommandSource::Prompt,
                source_info: source_info.clone(),
            });
        }
        let source_info = match &self.template.origin {
            PromptTemplateOrigin::Inline => pi_plugin::CommandSourceInfo {
                path: String::new(),
                source: "inline".to_string(),
                scope: pi_plugin::CommandSourceScope::Temporary,
                origin: pi_plugin::CommandSourceOrigin::TopLevel,
                base_dir: None,
                changelog_path: None,
            },
            PromptTemplateOrigin::File { path, source } => pi_plugin::CommandSourceInfo {
                path: path.to_string_lossy().into_owned(),
                source: "local".to_string(),
                scope: match source.kind {
                    PromptTemplateSourceKind::Project => pi_plugin::CommandSourceScope::Project,
                    PromptTemplateSourceKind::User => pi_plugin::CommandSourceScope::User,
                    PromptTemplateSourceKind::Additional => {
                        pi_plugin::CommandSourceScope::Temporary
                    }
                },
                origin: pi_plugin::CommandSourceOrigin::TopLevel,
                base_dir: (!source.root.as_os_str().is_empty())
                    .then(|| base_dir_for_root(&source.root)),
                changelog_path: None,
            },
        };
        Some(pi_plugin::CommandMetadata {
            source: pi_plugin::CommandSource::Prompt,
            source_info,
        })
    }

    async fn execute(
        &self,
        context: CommandContext,
        arguments: String,
    ) -> Result<CommandOutcome, CommandError> {
        if context.signal().is_aborted() {
            return Err(CommandError::Aborted);
        }
        Ok(CommandOutcome::TransformInput(
            format_prompt_template_invocation(&self.template, &parse_command_args(&arguments)),
        ))
    }
}

#[pi_plugin::plugin]
impl Plugin for PromptTemplatesPlugin {
    fn id(&self) -> PluginId {
        PluginId::new("prompt-templates")
    }

    fn register(&self, context: &mut RegisterContext<'_>) -> pi_plugin::Result<()> {
        for template in &self.templates {
            context.register_command(Arc::new(PromptTemplateCommand {
                template: template.clone(),
            }))?;
        }
        Ok(())
    }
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

fn load_path(
    path: &Path,
    source: &PromptTemplateSource,
) -> (Vec<PromptTemplate>, Vec<PromptTemplateDiagnostic>) {
    let entry = PromptPathEntry::new(path, source.kind);
    let loaded_paths = HashSet::new();
    let mut disabled_auto_paths = HashSet::new();
    load_entry(&entry, source, &loaded_paths, &mut disabled_auto_paths)
}

fn load_entry(
    entry: &PromptPathEntry,
    source: &PromptTemplateSource,
    loaded_paths: &HashSet<PathBuf>,
    disabled_auto_paths: &mut HashSet<PathBuf>,
) -> (Vec<PromptTemplate>, Vec<PromptTemplateDiagnostic>) {
    let path = &entry.path;
    let metadata = match std::fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if entry.report_missing {
                return (
                    Vec::new(),
                    vec![diagnostic(
                        PromptTemplateDiagnosticCode::MissingPath,
                        "Prompt template path does not exist".to_string(),
                        path,
                        source,
                    )],
                );
            }
            return (Vec::new(), Vec::new());
        }
        Err(error) => {
            return (
                Vec::new(),
                vec![diagnostic(
                    PromptTemplateDiagnosticCode::FileInfoFailed,
                    error.to_string(),
                    path,
                    source,
                )],
            );
        }
    };

    let mut candidates = Vec::new();
    let mut diagnostics = Vec::new();
    if metadata.is_file() {
        if path.extension().is_none_or(|extension| extension != "md") {
            return (Vec::new(), Vec::new());
        }
        candidates.push(normalize_lexical(&absolute(path)));
    } else if metadata.is_dir() {
        if entry.recursive {
            let mut visited_dirs = HashSet::new();
            collect_markdown_files_recursive(
                path,
                source,
                &mut visited_dirs,
                &mut candidates,
                &mut diagnostics,
            );
        } else {
            collect_markdown_files_flat(path, source, &mut candidates, &mut diagnostics);
        }
    } else {
        return (Vec::new(), Vec::new());
    }

    let default_base = if metadata.is_file() {
        path.parent().unwrap_or(path)
    } else {
        path.as_path()
    };
    let pattern_base = entry.pattern_base_dir.as_deref().unwrap_or(default_base);

    let mut templates = Vec::new();
    for candidate in candidates {
        if entry.overrides_only && disabled_auto_paths.contains(&candidate) {
            continue;
        }
        if !entry.patterns.is_empty() {
            let enabled = if entry.overrides_only {
                is_enabled_by_overrides(&candidate, &entry.patterns, pattern_base)
            } else {
                is_enabled_by_patterns(&candidate, &entry.patterns, pattern_base)
            };
            if !enabled {
                if !entry.overrides_only {
                    disabled_auto_paths.insert(candidate);
                }
                continue;
            }
        }
        if loaded_paths.contains(&candidate) {
            continue;
        }
        match load_template_with_source_info(&candidate, source, entry.source_info.as_ref()) {
            Ok(template) => templates.push(template),
            Err(diagnostic) => diagnostics.push(diagnostic),
        }
    }
    (templates, diagnostics)
}

fn collect_markdown_files_flat(
    dir: &Path,
    source: &PromptTemplateSource,
    candidates: &mut Vec<PathBuf>,
    diagnostics: &mut Vec<PromptTemplateDiagnostic>,
) {
    let mut entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries.filter_map(Result::ok).collect::<Vec<_>>(),
        Err(error) => {
            diagnostics.push(diagnostic(
                PromptTemplateDiagnosticCode::ListFailed,
                error.to_string(),
                dir,
                source,
            ));
            return;
        }
    };
    entries.sort_by_key(std::fs::DirEntry::file_name);
    for entry in entries {
        let visible_path = entry.path();
        if visible_path
            .extension()
            .is_none_or(|extension| extension != "md")
            || !visible_path.is_file()
        {
            continue;
        }
        candidates.push(normalize_lexical(&absolute(&visible_path)));
    }
}

fn collect_markdown_files_recursive(
    dir: &Path,
    source: &PromptTemplateSource,
    visited_dirs: &mut HashSet<PathBuf>,
    candidates: &mut Vec<PathBuf>,
    diagnostics: &mut Vec<PromptTemplateDiagnostic>,
) {
    let canonical =
        std::fs::canonicalize(dir).unwrap_or_else(|_| normalize_lexical(&absolute(dir)));
    if !visited_dirs.insert(canonical) {
        return;
    }
    let mut entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries.filter_map(Result::ok).collect::<Vec<_>>(),
        Err(error) => {
            diagnostics.push(diagnostic(
                PromptTemplateDiagnosticCode::ListFailed,
                error.to_string(),
                dir,
                source,
            ));
            return;
        }
    };
    entries.sort_by_key(std::fs::DirEntry::file_name);
    for entry in entries {
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        if name.starts_with('.') || name == "node_modules" {
            continue;
        }
        let visible_path = entry.path();
        let Ok(metadata) = std::fs::metadata(&visible_path) else {
            continue;
        };
        if metadata.is_dir() {
            collect_markdown_files_recursive(
                &visible_path,
                source,
                visited_dirs,
                candidates,
                diagnostics,
            );
        } else if metadata.is_file()
            && visible_path
                .extension()
                .is_some_and(|extension| extension == "md")
        {
            candidates.push(normalize_lexical(&absolute(&visible_path)));
        }
    }
}

#[cfg(test)]
fn load_template(
    path: &Path,
    source: &PromptTemplateSource,
) -> Result<PromptTemplate, PromptTemplateDiagnostic> {
    load_template_with_source_info(path, source, None)
}

fn load_template_with_source_info(
    path: &Path,
    source: &PromptTemplateSource,
    source_info_template: Option<&pi_plugin::CommandSourceInfo>,
) -> Result<PromptTemplate, PromptTemplateDiagnostic> {
    let raw = std::fs::read_to_string(path).map_err(|error| {
        diagnostic(
            PromptTemplateDiagnosticCode::ReadFailed,
            error.to_string(),
            path,
            source,
        )
    })?;
    let document = parse_frontmatter::<PromptFrontmatterValue>(&raw).map_err(|error| {
        diagnostic(
            PromptTemplateDiagnosticCode::ParseFailed,
            error.to_string(),
            path,
            source,
        )
    })?;
    let frontmatter = document
        .frontmatter
        .map(PromptFrontmatterValue::into_fields)
        .unwrap_or_default();
    let content = document.body;
    let description = frontmatter
        .description
        .and_then(PromptString::into_string)
        .filter(|description| !description.is_empty())
        .unwrap_or_else(|| first_line_description(&content));
    let argument_hint = frontmatter
        .argument_hint
        .and_then(PromptString::into_string)
        .filter(|argument_hint| !argument_hint.is_empty());
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("prompt")
        .strip_suffix(".md")
        .unwrap_or("prompt")
        .to_string();
    let file_path = normalize_lexical(&absolute(path));
    let source_info = source_info_template.map(|info| {
        let mut info = info.clone();
        info.path = file_path.to_string_lossy().into_owned();
        if info.base_dir.is_none() && !source.root.as_os_str().is_empty() {
            info.base_dir = Some(base_dir_for_root(&source.root));
        }
        info
    });
    Ok(PromptTemplate {
        name,
        description,
        argument_hint,
        content,
        origin: PromptTemplateOrigin::File {
            path: file_path,
            source: source.clone(),
        },
        source_info,
    })
}

#[derive(Default, Deserialize)]
struct PromptFrontmatter {
    description: Option<PromptString>,
    #[serde(rename = "argument-hint")]
    argument_hint: Option<PromptString>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum PromptFrontmatterValue {
    Fields(PromptFrontmatter),
    Other(serde::de::IgnoredAny),
}

impl PromptFrontmatterValue {
    fn into_fields(self) -> PromptFrontmatter {
        match self {
            Self::Fields(fields) => fields,
            Self::Other(_) => PromptFrontmatter::default(),
        }
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum PromptString {
    String(String),
    Other(serde::de::IgnoredAny),
}

impl PromptString {
    fn into_string(self) -> Option<String> {
        match self {
            Self::String(value) => Some(value),
            Self::Other(_) => None,
        }
    }
}

fn first_line_description(content: &str) -> String {
    let Some(line) = content.lines().find(|line| !line.trim().is_empty()) else {
        return String::new();
    };
    let mut description = line.chars().take(60).collect::<String>();
    if line.chars().count() > 60 {
        description.push_str("...");
    }
    description
}

fn diagnostic(
    code: PromptTemplateDiagnosticCode,
    message: String,
    path: &Path,
    source: &PromptTemplateSource,
) -> PromptTemplateDiagnostic {
    PromptTemplateDiagnostic {
        code,
        message,
        path: normalize_lexical(&absolute(path)),
        source: source.clone(),
        winner_path: None,
    }
}

/// Parses command arguments with Pi's single/double-quote rules.
pub fn parse_command_args(arguments: &str) -> Vec<String> {
    let characters = arguments.chars().collect::<Vec<_>>();
    let mut parsed = Vec::new();
    let mut current = String::new();
    let mut has_token = false;
    let mut quote = None;
    let mut quote_start = 0;
    let mut index = 0;
    while index < characters.len() {
        let character = characters[index];
        if let Some(expected) = quote {
            if character == '\\' && characters.get(index + 1) == Some(&expected) {
                current.push(expected);
                index += 1;
            } else if character == expected {
                quote = None;
            } else {
                current.push(character);
            }
        } else if matches!(character, '\'' | '"') && !has_token {
            quote = Some(character);
            quote_start = index;
            has_token = true;
        } else if is_command_whitespace(character) {
            if has_token {
                parsed.push(std::mem::take(&mut current));
                has_token = false;
            }
        } else {
            current.push(character);
            has_token = true;
        }
        if quote.is_some() && index == characters.len() - 1 {
            // No closing quote: reread from its start, keeping the quote literal.
            quote = None;
            current.clear();
            current.push(characters[quote_start]);
            index = quote_start;
        }
        index += 1;
    }
    if has_token {
        parsed.push(current);
    }
    parsed
}

fn is_command_whitespace(character: char) -> bool {
    // JavaScript's /\s/ includes BOM but not Unicode's NEXT LINE (U+0085).
    character == '\u{feff}' || (character.is_whitespace() && character != '\u{85}')
}

/// Substitutes `$N`, `$@`, `$ARGUMENTS`, `${target:-default}`, and `${@:N[:L]}`.
/// Argument and default values are inserted literally, without recursive expansion.
pub fn substitute_args(content: &str, arguments: &[String]) -> String {
    let all_arguments = arguments.join(" ");
    let mut output = String::with_capacity(content.len());
    let mut index = 0;
    while index < content.len() {
        let remaining = &content[index..];
        if !remaining.starts_with('$') {
            let character = remaining.chars().next().expect("non-empty remainder");
            output.push(character);
            index += character.len_utf8();
            continue;
        }
        if let Some(rest) = remaining.strip_prefix("$ARGUMENTS") {
            output.push_str(&all_arguments);
            index = content.len() - rest.len();
            continue;
        }
        if let Some(rest) = remaining.strip_prefix("$@") {
            output.push_str(&all_arguments);
            index = content.len() - rest.len();
            continue;
        }
        if let Some(rest) = remaining.strip_prefix("${")
            && let Some(end) = rest.find('}')
            && let Some((target, default)) = rest[..end].split_once(":-")
        {
            let value = if matches!(target, "@" | "ARGUMENTS") {
                Some(all_arguments.as_str())
            } else if let Some(number) = parse_argument_number(target) {
                number
                    .checked_sub(1)
                    .and_then(|argument_index| arguments.get(argument_index))
                    .map(String::as_str)
            } else {
                output.push('$');
                index += 1;
                continue;
            };
            output.push_str(value.filter(|value| !value.is_empty()).unwrap_or(default));
            index += 2 + end + 1;
            continue;
        }
        if let Some(rest) = remaining.strip_prefix("${@:")
            && let Some(end) = rest.find('}')
            && let Some(replacement) = substitute_slice(&rest[..end], arguments)
        {
            output.push_str(&replacement);
            index += 4 + end + 1;
            continue;
        }
        let digits = remaining[1..]
            .bytes()
            .take_while(u8::is_ascii_digit)
            .count();
        if digits > 0 {
            let number = remaining[1..1 + digits].parse::<usize>().unwrap_or(0);
            if let Some(argument) = number
                .checked_sub(1)
                .and_then(|argument_index| arguments.get(argument_index))
            {
                output.push_str(argument);
            }
            index += 1 + digits;
            continue;
        }
        output.push('$');
        index += 1;
    }
    output
}

fn parse_argument_number(value: &str) -> Option<usize> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    // A valid but oversized JS number still matches the placeholder; it is
    // simply past the argument list rather than an invalid expression.
    Some(value.parse().unwrap_or(usize::MAX))
}

fn substitute_slice(slice: &str, arguments: &[String]) -> Option<String> {
    let mut parts = slice.split(':');
    let start = parse_argument_number(parts.next()?)?.saturating_sub(1);
    let length = match parts.next() {
        Some(value) => Some(parse_argument_number(value)?),
        None => None,
    };
    if parts.next().is_some() {
        return None;
    }
    let end = length.map_or(arguments.len(), |length| {
        start.saturating_add(length).min(arguments.len())
    });
    Some(
        arguments
            .get(start.min(arguments.len())..end)
            .unwrap_or_default()
            .join(" "),
    )
}

pub fn format_prompt_template_invocation(
    template: &PromptTemplate,
    arguments: &[String],
) -> String {
    substitute_args(&template.content, arguments)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pi_test_support::ScriptedProviderPlugin;

    fn options(root: &Path) -> PromptTemplateLoaderOptions {
        PromptTemplateLoaderOptions {
            cwd: root.to_path_buf(),
            agent_dir: root.join("agent"),
            additional_paths: Vec::new(),
            sourced_paths: Vec::new(),
            default_override_patterns: PromptOverridePatterns::default(),
            include_defaults: false,
            project_trusted: true,
        }
    }

    #[test]
    fn loads_markdown_non_recursively_in_path_and_filename_order() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("a/nested")).unwrap();
        std::fs::create_dir_all(root.path().join("b")).unwrap();
        std::fs::write(
            root.path().join("a/one.md"),
            "---\ndescription: One template\nargument-hint: <file>\n---\nHello $1",
        )
        .unwrap();
        std::fs::write(root.path().join("a/nested/ignored.md"), "Ignored").unwrap();
        std::fs::write(root.path().join("b/two.md"), "First line description\nBody").unwrap();
        let mut options = options(root.path());
        options.additional_paths = vec![root.path().join("a"), root.path().join("b")];

        let plugin = PromptTemplatesPlugin::load(options);

        assert!(plugin.diagnostics().is_empty());
        assert_eq!(
            plugin
                .templates()
                .iter()
                .map(|template| template.name.as_str())
                .collect::<Vec<_>>(),
            vec!["one", "two"]
        );
        assert_eq!(plugin.templates()[0].description, "One template");
        assert_eq!(
            plugin.templates()[0].argument_hint.as_deref(),
            Some("<file>")
        );
        assert_eq!(plugin.templates()[0].content, "Hello $1");
        assert_eq!(plugin.templates()[1].description, "First line description");
        assert!(plugin.templates().iter().all(|template| {
            template.source().is_some_and(|source| {
                source.kind == PromptTemplateSourceKind::Additional && source.root.is_absolute()
            })
        }));
    }

    #[test]
    fn prompt_templates_share_bom_crlf_and_multiline_yaml_handling() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("review.md");
        std::fs::write(
            &path,
            "\u{feff}---\r\ndescription: |\r\n  Review carefully\r\nargument-hint: <file>\r\n---\r\n\r\nReview $1\r\n",
        )
        .unwrap();
        let source = PromptTemplateSource {
            kind: PromptTemplateSourceKind::Additional,
            root: root.path().to_path_buf(),
        };

        let template = load_template(&path, &source).unwrap();

        assert_eq!(template.description, "Review carefully\n");
        assert_eq!(template.argument_hint.as_deref(), Some("<file>"));
        assert_eq!(template.content, "Review $1");
    }

    #[test]
    fn non_mapping_prompt_frontmatter_is_ignored_like_pi() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("review.md");
        std::fs::write(&path, "---\nmetadata\n---\nReview $1").unwrap();
        let source = PromptTemplateSource {
            kind: PromptTemplateSourceKind::Additional,
            root: root.path().to_path_buf(),
        };

        let template = load_template(&path, &source).unwrap();

        assert_eq!(template.description, "Review $1");
        assert_eq!(template.argument_hint, None);
        assert_eq!(template.content, "Review $1");
    }

    #[test]
    fn source_and_parse_diagnostics_are_preserved() {
        let root = tempfile::tempdir().unwrap();
        let broken = root.path().join("broken.md");
        std::fs::write(&broken, "---\ndescription: [unterminated\n---\nBody").unwrap();
        let mut options = options(root.path());
        options.additional_paths = vec![broken.clone()];

        let plugin = PromptTemplatesPlugin::load(options);

        assert!(plugin.templates().is_empty());
        assert_eq!(plugin.diagnostics().len(), 1);
        assert_eq!(
            plugin.diagnostics()[0].code,
            PromptTemplateDiagnosticCode::ParseFailed
        );
        assert_eq!(plugin.diagnostics()[0].path, broken);
        assert_eq!(
            plugin.diagnostics()[0].source.kind,
            PromptTemplateSourceKind::Additional
        );
    }

    #[test]
    fn sourced_loader_preserves_arbitrary_caller_provenance_exactly() {
        #[derive(Debug, Clone, PartialEq, Eq)]
        struct Provenance {
            scope: &'static str,
            priority: u8,
        }

        let root = tempfile::tempdir().unwrap();
        let valid = root.path().join("valid.md");
        let broken = root.path().join("broken.md");
        std::fs::write(&valid, "---\ndescription: Valid\n---\nBody").unwrap();
        std::fs::write(&broken, "---\ndescription: [unterminated\n---\nBody").unwrap();
        let valid_source = Provenance {
            scope: "project",
            priority: 1,
        };
        let broken_source = Provenance {
            scope: "user",
            priority: 2,
        };

        let catalog = load_sourced_prompt_templates([
            PromptTemplateSourceInput {
                path: valid,
                source: valid_source.clone(),
            },
            PromptTemplateSourceInput {
                path: broken,
                source: broken_source.clone(),
            },
        ]);

        assert_eq!(catalog.prompt_templates.len(), 1);
        assert_eq!(catalog.prompt_templates[0].source, valid_source);
        assert_eq!(catalog.diagnostics.len(), 1);
        assert_eq!(catalog.diagnostics[0].source, broken_source);
    }

    #[cfg(unix)]
    #[test]
    fn explicit_and_symlinked_files_keep_the_visible_name() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("target.md");
        let linked = root.path().join("link.md");
        std::fs::write(&target, "---\ndescription: Target\n---\nTarget body").unwrap();
        symlink(&target, &linked).unwrap();
        let mut options = options(root.path());
        options.additional_paths = vec![target, linked.clone()];

        let plugin = PromptTemplatesPlugin::load(options);

        assert_eq!(
            plugin
                .templates()
                .iter()
                .map(|template| template.name.as_str())
                .collect::<Vec<_>>(),
            vec!["target", "link"]
        );
        assert_eq!(plugin.templates()[1].file_path(), Some(linked.as_path()));
    }

    #[test]
    fn argument_parsing_and_every_placeholder_match_pi() {
        let arguments = parse_command_args("'hello world' test third");
        assert_eq!(arguments, vec!["hello world", "test", "third"]);
        assert_eq!(
            substitute_args("$1|$2|$9|${@:2}|${@:2:1}|$ARGUMENTS|$@", &arguments),
            "hello world|test||test third|test|hello world test third|hello world test third"
        );
    }

    #[test]
    fn argument_parsing_matches_current_legacy_quote_and_whitespace_rules() {
        // Cases from legacy/pi/packages/coding-agent/test/prompt-templates.test.ts.
        let cases: &[(&str, &[&str])] = &[
            (r#""" " ""#, &["", " "]),
            ("a '' c", &["a", "", "c"]),
            (r#"a """#, &["a", ""]),
            (
                "why doesn't the user's cache work",
                &["why", "doesn't", "the", "user's", "cache", "work"],
            ),
            (r#""quoted \"text\"""#, &[r#"quoted "text""#]),
            (r#"'it\'s here' next"#, &["it's here", "next"]),
            (
                r#""C:\dir\file" '\\server\share'"#,
                &[r#"C:\dir\file"#, r#"\\server\share"#],
            ),
            (r#""it's" 'a\"b'"#, &["it's", r#"a\"b"#]),
            (r#"say \"hi"#, &["say", r#"\"hi"#]),
            ("'tis the season", &["'tis", "the", "season"]),
            (r#"say "hello world"#, &["say", "\"hello", "world"]),
            ("a '", &["a", "'"]),
            (r#""abc\""#, &[r#""abc\""#]),
            (r#""it's" 'x"#, &["it's", "'x"]),
            ("a\n\n\tb  c", &["a", "b", "c"]),
            ("\"line1\nline2\" second", &["line1\nline2", "second"]),
            ("a\u{feff}b\u{a0}c\u{2028}d", &["a", "b", "c", "d"]),
            ("a\u{85}b", &["a\u{85}b"]),
            (r#""a""b c""#, &[r#"a"b"#, r#"c""#]),
        ];
        for (input, expected) in cases {
            assert_eq!(parse_command_args(input), *expected, "input: {input:?}");
        }
    }

    #[test]
    fn argument_defaults_match_legacy_without_recursive_substitution() {
        let cases: &[(&str, &[&str], &str)] = &[
            (
                "List exactly ${1:-7} next steps",
                &[],
                "List exactly 7 next steps",
            ),
            ("${1:-7} ${2:-brief}", &["3"], "3 brief"),
            ("${1:-7} ${2:-brief}", &["3", "verbose"], "3 verbose"),
            ("Mode: ${1:-brief}", &[""], "Mode: brief"),
            (
                "${@:-default}\n${ARGUMENTS:-default}",
                &[],
                "default\ndefault",
            ),
            (
                "${@:-default}|${ARGUMENTS:-default}",
                &[""],
                "default|default",
            ),
            ("${@:-default}|${ARGUMENTS:-default}", &["", ""], " | "),
            (
                "${@:-default}|${ARGUMENTS:-default}",
                &["a", "b"],
                "a b|a b",
            ),
            ("${1:-$ARGUMENTS}", &["$1"], "$1"),
            ("${3:-$ARGUMENTS $@ $1}", &["a", "b"], "$ARGUMENTS $@ $1"),
            ("${1:-seven steps}", &[], "seven steps"),
            ("$1 ${2:-x} $ARGUMENTS", &["a"], "a x a"),
            ("${0:-zero}|${01:-first}|${2:-}", &["a"], "zero|a|"),
            ("${1:-a\nb}", &[], "a\nb"),
            ("${1:-${2:-inner}}", &[], "${2:-inner}"),
            (
                "${name:-x}|${-1:-x}|${1:-open",
                &[],
                "${name:-x}|${-1:-x}|${1:-open",
            ),
            ("${@:+1}|${@:1:+1}", &["a"], "${@:+1}|${@:1:+1}"),
            (
                "${@:999999999999999999999999}|${@:1:999999999999999999999999}",
                &["a", "b"],
                "|a b",
            ),
        ];
        for (template, args, expected) in cases {
            let args = args
                .iter()
                .map(|arg| (*arg).to_string())
                .collect::<Vec<_>>();
            assert_eq!(
                substitute_args(template, &args),
                *expected,
                "template: {template:?}, args: {args:?}"
            );
        }
    }

    #[tokio::test]
    async fn registered_template_command_preserves_empty_args_for_defaults() {
        let template = PromptTemplate::from_file(
            "review",
            "Review a file",
            "/prompts/review.md",
            PromptTemplateSource {
                kind: PromptTemplateSourceKind::User,
                root: "/prompts".into(),
            },
            "Review $2. Focus: ${1:-correctness}.",
        );
        let runtime = pi_runtime::PiRuntime::builder()
            .provider(ScriptedProviderPlugin::scripted([]))
            .plugin(PromptTemplatesPlugin::from_templates([template]))
            .build()
            .unwrap();
        for input in [r#"/review "" src/index.ts"#, "/review '' src/index.ts"] {
            assert_eq!(
                runtime.execute_command(input).await.unwrap(),
                Some(CommandOutcome::TransformInput(
                    "Review src/index.ts. Focus: correctness.".to_string()
                ))
            );
        }
    }

    #[tokio::test]
    async fn registered_template_command_expands_before_agent_input() {
        let template = PromptTemplate::from_file(
            "review",
            "Review a file",
            "/prompts/review.md",
            PromptTemplateSource {
                kind: PromptTemplateSourceKind::User,
                root: "/prompts".into(),
            },
            "Review $1 with ${@:2}",
        )
        .with_argument_hint("<file> [focus]");
        let runtime = pi_runtime::PiRuntime::builder()
            .provider(ScriptedProviderPlugin::scripted([]))
            .plugin(PromptTemplatesPlugin::from_templates([template]))
            .build()
            .unwrap();

        assert_eq!(
            runtime
                .execute_command("/review 'a b.rs' safety")
                .await
                .unwrap(),
            Some(CommandOutcome::TransformInput(
                "Review a b.rs with safety".to_string()
            ))
        );
        let spec = runtime
            .command_specs()
            .into_iter()
            .find(|spec| spec.name == "review")
            .unwrap();
        assert_eq!(spec.argument_hint.as_deref(), Some("<file> [focus]"));
    }

    #[test]
    fn missing_path_reports_only_when_requested_and_collision_records_winner() {
        let root = tempfile::tempdir().unwrap();
        let dir_a = root.path().join("a");
        let dir_b = root.path().join("b");
        std::fs::create_dir_all(&dir_a).unwrap();
        std::fs::create_dir_all(&dir_b).unwrap();
        let winner = dir_a.join("dup.md");
        let loser = dir_b.join("dup.md");
        std::fs::write(&winner, "Winner body").unwrap();
        std::fs::write(&loser, "Loser body").unwrap();
        let missing_reported = root.path().join("missing-cli.md");
        let missing_silent = root.path().join("missing-silent.md");

        let mut opts = options(root.path());
        opts.sourced_paths = vec![
            PromptPathEntry::new(&dir_a, PromptTemplateSourceKind::Project),
            PromptPathEntry::new(&dir_b, PromptTemplateSourceKind::User),
            PromptPathEntry::new(&missing_reported, PromptTemplateSourceKind::Additional)
                .report_missing(true),
            PromptPathEntry::new(&missing_silent, PromptTemplateSourceKind::Additional)
                .report_missing(false),
        ];

        let plugin = PromptTemplatesPlugin::load(opts);
        assert_eq!(plugin.templates().len(), 1);
        assert_eq!(plugin.templates()[0].file_path(), Some(winner.as_path()));

        assert_eq!(plugin.diagnostics().len(), 2);
        let collision = plugin
            .diagnostics()
            .iter()
            .find(|d| d.code == PromptTemplateDiagnosticCode::Collision)
            .unwrap();
        assert_eq!(collision.path, loser);
        assert_eq!(collision.winner_path.as_deref(), Some(winner.as_path()));

        let missing = plugin
            .diagnostics()
            .iter()
            .find(|d| d.code == PromptTemplateDiagnosticCode::MissingPath)
            .unwrap();
        assert_eq!(missing.path, missing_reported);
        assert_eq!(missing.message, "Prompt template path does not exist");
        assert_eq!(missing.winner_path, None);
    }

    #[tokio::test]
    async fn sourced_entries_propagate_command_source_info_to_runtime_catalog() {
        let root = tempfile::tempdir().unwrap();
        let pkg_dir = root.path().join("pkg/prompts");
        let cli_file = root.path().join("cli.md");
        std::fs::create_dir_all(&pkg_dir).unwrap();
        let pkg_file = pkg_dir.join("release.md");
        std::fs::write(&pkg_file, "---\ndescription: Release flow\n---\nShip $1").unwrap();
        std::fs::write(&cli_file, "---\ndescription: CLI prompt\n---\nRun $1").unwrap();

        let mut opts = options(root.path());
        opts.sourced_paths = vec![
            PromptPathEntry::new(&pkg_file, PromptTemplateSourceKind::User).with_source_info(
                pi_plugin::CommandSourceInfo {
                    path: String::new(),
                    source: "npm:@acme/prompts".to_string(),
                    scope: pi_plugin::CommandSourceScope::User,
                    origin: pi_plugin::CommandSourceOrigin::Package,
                    base_dir: Some(root.path().join("pkg").to_string_lossy().into_owned()),
                    changelog_path: None,
                },
            ),
            PromptPathEntry::new(&cli_file, PromptTemplateSourceKind::Additional).with_source_info(
                pi_plugin::CommandSourceInfo {
                    path: String::new(),
                    source: "cli".to_string(),
                    scope: pi_plugin::CommandSourceScope::Temporary,
                    origin: pi_plugin::CommandSourceOrigin::TopLevel,
                    base_dir: None,
                    changelog_path: None,
                },
            ),
        ];

        let runtime = pi_runtime::PiRuntime::builder()
            .provider(ScriptedProviderPlugin::scripted([]))
            .plugin(PromptTemplatesPlugin::load(opts))
            .build()
            .unwrap();

        let catalog = runtime.command_catalog();
        let release = catalog.iter().find(|e| e.spec.name == "release").unwrap();
        assert_eq!(release.metadata.source, pi_plugin::CommandSource::Prompt);
        assert_eq!(release.metadata.source_info.source, "npm:@acme/prompts");
        assert_eq!(
            release.metadata.source_info.scope,
            pi_plugin::CommandSourceScope::User
        );
        assert_eq!(
            release.metadata.source_info.origin,
            pi_plugin::CommandSourceOrigin::Package
        );
        assert_eq!(
            release.metadata.source_info.path,
            pkg_file.to_string_lossy()
        );
        assert_eq!(
            release.metadata.source_info.base_dir.as_deref(),
            Some(root.path().join("pkg").to_string_lossy().as_ref())
        );

        let cli = catalog.iter().find(|e| e.spec.name == "cli").unwrap();
        assert_eq!(cli.metadata.source_info.source, "cli");
        assert_eq!(
            cli.metadata.source_info.scope,
            pi_plugin::CommandSourceScope::Temporary
        );
        assert_eq!(
            cli.metadata.source_info.origin,
            pi_plugin::CommandSourceOrigin::TopLevel
        );
        assert_eq!(cli.metadata.source_info.path, cli_file.to_string_lossy());
        assert_eq!(
            cli.metadata.source_info.base_dir.as_deref(),
            Some(root.path().to_string_lossy().as_ref())
        );
    }

    #[test]
    fn override_patterns_filter_default_and_recursive_settings_entries_without_self_collision() {
        let root = tempfile::tempdir().unwrap();
        let project_pi = root.path().join(".pi");
        let project_prompts = project_pi.join("prompts");
        let nested_dir = project_pi.join("extra/nested");
        let user_dir = root.path().join("agent");
        let user_prompts = user_dir.join("prompts");
        std::fs::create_dir_all(&project_prompts).unwrap();
        std::fs::create_dir_all(&nested_dir).unwrap();
        std::fs::create_dir_all(&user_prompts).unwrap();

        std::fs::write(project_prompts.join("keep.md"), "Keep").unwrap();
        std::fs::write(project_prompts.join("drop.md"), "Drop").unwrap();
        std::fs::write(project_prompts.join("force_drop.md"), "Force drop").unwrap();
        std::fs::write(nested_dir.join("deep.md"), "Deep nested").unwrap();
        std::fs::write(nested_dir.join("skip.md"), "Skip nested").unwrap();
        std::fs::write(user_prompts.join("global_keep.md"), "Global keep").unwrap();
        std::fs::write(user_prompts.join("global_skip.md"), "Global skip").unwrap();

        // Project settings: exclude all prompts/*.md, re-include keep & force_drop, then force-exclude force_drop;
        // plus recursive extra/ excluding skip.md by basename.
        let project_patterns = vec![
            "!prompts/*.md".to_string(),
            "+prompts/keep.md".to_string(),
            "+prompts/force_drop.md".to_string(),
            "-prompts/force_drop.md".to_string(),
            "!skip.md".to_string(),
        ];
        let user_patterns = vec!["-prompts/global_skip.md".to_string()];

        let mut opts = PromptTemplateLoaderOptions::new(root.path(), &user_dir);
        opts.default_override_patterns = PromptOverridePatterns {
            project_base: Some(project_pi.clone()),
            project_patterns: project_patterns.clone(),
            user_base: Some(user_dir.clone()),
            user_patterns,
        };
        opts.sourced_paths = vec![
            // Also list `prompts` explicitly as in settings.prompts: should not self-collide with auto-discovery.
            PromptPathEntry::new(&project_prompts, PromptTemplateSourceKind::Project)
                .recursive(true)
                .with_patterns(project_patterns.clone(), &project_pi),
            PromptPathEntry::new(project_pi.join("extra"), PromptTemplateSourceKind::Project)
                .recursive(true)
                .with_patterns(project_patterns, &project_pi),
        ];

        let plugin = PromptTemplatesPlugin::load(opts);
        assert!(
            plugin.diagnostics().is_empty(),
            "unexpected diagnostics: {:?}",
            plugin.diagnostics()
        );
        let names: Vec<&str> = plugin
            .templates()
            .iter()
            .map(|template| template.name.as_str())
            .collect();
        assert_eq!(names, vec!["keep", "global_keep", "deep"]);
    }
}
