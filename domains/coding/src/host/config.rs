use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::PathBuf;

use pi_core::ThinkingLevel;
use pi_js_package_manager::ResolveRequest as JsResolveRequest;

use crate::Features;

/// Product host configuration shared by every Pi presentation adapter.
///
/// Holds caller-supplied ceilings, paths, and explicit overrides. Per-generation
/// settings snapshots, scoped resource paths, and diagnostics are resolved
/// separately into [`crate::host::settings::GenerationSettings`] without mutating
/// this host configuration.
#[derive(Debug, Clone)]
pub struct Config {
    /// Host ceiling for first-party runtime features; settings may disable allowed features.
    pub features: Features,
    pub cwd: PathBuf,
    /// Complete environment for direct runtime composition; managed sessions supply their own saved spec.
    pub workspace: Option<pi_workspace::WorkspaceSnapshot>,
    pub agent_dir: PathBuf,
    pub session_path: PathBuf,
    pub model: Option<String>,
    pub thinking: Option<ThinkingLevel>,
    pub fallback_model: String,
    pub base_url: String,
    pub api_key: Option<String>,
    pub provider: String,
    pub requested_provider: Option<String>,
    pub trust_override: Option<bool>,
    pub native_plugins: Vec<PathBuf>,
    pub extensions: Vec<String>,
    pub discover_extensions: bool,
    /// CLI-level ceiling that keeps every registered tool inactive for this run.
    pub disable_tools: bool,
    pub selected_tools: Option<Vec<String>>,
    /// Skip startup operations that may access the network.
    pub offline: bool,
    /// Explicit skill files/directories (`--skill`), retained independently of discovered settings on reload.
    pub explicit_skill_paths: Vec<PathBuf>,
    /// Whether to automatically discover default, settings, configured-package, and Hermes skills (`--no-skills` / `-ns`).
    pub discover_skills: bool,
    /// Explicit prompt template files/directories (`--prompt-template`), retained independently of discovered settings on reload.
    pub explicit_prompt_paths: Vec<PathBuf>,
    /// Whether to automatically discover default, settings, and configured-package prompt templates (`--no-prompt-templates` / `-np`).
    pub discover_prompt_templates: bool,
    /// Selected named preset in `<agent_dir>/workspaces.json` (`--workspace <name>`).
    pub workspace_preset: Option<String>,
    /// Additional workspace root directories supplied explicitly (`--add-dir <dir>`).
    pub additional_dirs: Vec<PathBuf>,
    /// Whether to load `<agent_dir>/workspaces.json`.
    pub load_workspace_config: bool,
    /// ACP clients supply their own transient MCP servers instead of local files.
    pub load_mcp_config: bool,
    pub extension_flag_values: BTreeMap<String, serde_json::Value>,
}

impl Config {
    pub fn new(cwd: PathBuf, agent_dir: PathBuf) -> Self {
        let provider = "openai-compatible".to_string();
        let api_key = std::env::var("OPENAI_API_KEY")
            .ok()
            .filter(|key| !key.trim().is_empty());
        let fallback_model = std::env::var("OPENAI_MODEL")
            .ok()
            .filter(|model| !model.trim().is_empty())
            .unwrap_or_else(|| "gpt-4o-mini".to_string());
        let base_url = std::env::var("OPENAI_BASE_URL")
            .ok()
            .filter(|url| !url.trim().is_empty())
            .unwrap_or_else(|| "https://api.openai.com/v1".to_string());
        let session_path = agent_dir
            .join("sessions")
            .join(format!("{}.jsonl", uuid::Uuid::now_v7()));
        Self {
            features: Features::default(),
            workspace: None,
            cwd,
            agent_dir,
            session_path,
            model: None,
            thinking: None,
            fallback_model,
            base_url,
            api_key,
            provider,
            requested_provider: None,
            trust_override: None,
            native_plugins: Vec::new(),
            extensions: Vec::new(),
            discover_extensions: true,
            disable_tools: false,
            selected_tools: None,
            offline: false,
            explicit_skill_paths: Vec::new(),
            discover_skills: true,
            explicit_prompt_paths: Vec::new(),
            discover_prompt_templates: true,
            workspace_preset: None,
            additional_dirs: Vec::new(),
            load_workspace_config: true,
            load_mcp_config: true,
            extension_flag_values: BTreeMap::new(),
        }
    }

    /// Intersects the host ceiling with one generation's resolved feature settings.
    pub(crate) fn effective_features(&self, settings: &pi_settings::SettingsValues) -> Features {
        let requested = settings.features;
        Features {
            hashline: self.features.hashline && requested.hashline,
            memory: self.features.memory && requested.memory,
            subagents: self.features.subagents && requested.subagents,
            schedule: self.features.schedule && requested.schedule,
            skills: self.features.skills && requested.skills,
            prompt_templates: self.features.prompt_templates && requested.prompt_templates,
            session_transfer: self.features.session_transfer && requested.session_transfer,
            tidy: self.features.tidy && requested.tidy,
        }
    }

    pub fn javascript_resolve_request(&self, project_trusted: bool) -> JsResolveRequest {
        JsResolveRequest {
            cwd: self.cwd.clone(),
            agent_dir: self.agent_dir.clone(),
            project_trusted,
            explicit_sources: self.extensions.clone(),
            discover_extensions: self.discover_extensions,
            offline: self.offline,
        }
    }

    /// Builds a [`pi_settings::SettingsContext`] reflecting `cwd`, `project_trusted`, and any
    /// active `workspace_preset` when `load_workspace_config` is enabled.
    pub fn settings_context(&self, project_trusted: bool) -> pi_settings::SettingsContext {
        if !self.load_workspace_config {
            return pi_settings::SettingsContext::new(&self.cwd, project_trusted);
        }
        crate::host::workspace_settings_context(
            &self.agent_dir,
            &self.cwd,
            self.workspace_preset.as_deref(),
            project_trusted,
        )
    }

    /// Resolve startup skill paths once so later sessions keep the same explicit resources.
    pub fn set_skill_paths(&mut self, paths: impl IntoIterator<Item = String>) {
        let cwd = pi_utils::path::absolute_from_current_dir(&self.cwd);
        self.explicit_skill_paths = paths
            .into_iter()
            .map(|path| cwd.join(expand_tilde_path(&path)))
            .collect();
    }

    /// Resolve startup prompt template paths once so later sessions keep the same explicit resources.
    pub fn set_prompt_paths(&mut self, paths: impl IntoIterator<Item = String>) {
        let cwd = pi_utils::path::absolute_from_current_dir(&self.cwd);
        self.explicit_prompt_paths = paths
            .into_iter()
            .map(|path| cwd.join(expand_tilde_path(&path)))
            .collect();
    }

    /// Applies a startup-only global session directory unless the adapter
    /// already selected an explicit session path.
    pub fn apply_session_dir_setting(&mut self, session_dir: Option<&str>, explicit: bool) {
        if explicit {
            return;
        }
        let Some(session_dir) = session_dir.filter(|path| !path.trim().is_empty()) else {
            return;
        };
        let directory = expand_tilde_path(session_dir);
        let file_name = self.session_path.file_name().map_or_else(
            || OsString::from(format!("{}.jsonl", uuid::Uuid::now_v7())),
            OsString::from,
        );
        self.session_path = directory.join(file_name);
    }
}

pub fn default_agent_dir() -> Option<PathBuf> {
    std::env::var_os("PI_AGENT_DIR")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".pi").join("agent"))
        })
}

pub(crate) fn expand_tilde_path(path: &str) -> PathBuf {
    if let Some(home) = std::env::var_os("HOME") {
        if path == "~" {
            return PathBuf::from(home);
        }
        if let Some(relative) = path.strip_prefix("~/") {
            return PathBuf::from(home).join(relative);
        }
    }
    PathBuf::from(path)
}
