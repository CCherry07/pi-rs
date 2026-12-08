#![warn(unreachable_pub)]

//! First-party native Starship-style pill footer plugin for `pi-rs`.
//!
//! - **Default build (`default = []`, zero Ratatui dependencies):** provides semantic configuration
//!   ([`StarlineConfig`]), optional persistence port ([`StarlineSettingsStore`]), self-contained
//!   session/model/thinking/compaction/usage/TPS state tracking via standard [`Plugin`] lifecycle
//!   hooks ([`runtime_state`]), non-blocking background probes ([`probes::ProbeManager`]), and
//!   the `/starline` slash command.
//! - **TUI build (`features = ["ratatui"]`):** implements [`pi_plugin::ratatui::TuiPlugin`],
//!   registering an interactive Starship-style clickable pill `Footer` (`TuiRegionWidget`),
//!   anchored detail popovers (`TuiOverlayPlacement::Popover`), optional top-border composer hints
//!   (`TuiEditorHint`), and the interactive `/starline` settings overlay — with zero Starline-
//!   specific logic inside `apps/pi-cli` and zero session-metrics bloat in `pi-plugin`.

mod command;
mod config;
#[cfg(feature = "ratatui")]
mod context_breakdown;
pub mod probes;
pub mod runtime_state;
mod store;

#[cfg(feature = "ratatui")]
pub(crate) mod tui;

use std::sync::Arc;

use pi_plugin::{
    AgentPluginContext, AgentSettledEvent, AgentStartEvent, MessageEndEvent, MessageEndPatch,
    ModelSelectEvent, Plugin, PluginError, PrepareContext, PrepareResult, RegisterContext,
    SessionBeforeCompactEvent, SessionBeforeCompactResult, SessionCompactEvent,
    SessionCompactFailedEvent, SessionInfoChangedEvent, SessionPluginContext, SessionShutdownEvent,
    SessionStartEvent, SessionTreeEvent, ThinkingLevelSelectEvent, ToolExecutionEndEvent,
};

pub use config::{
    StarlineConfig, StarlineConfigPatch, StarlineIconMode, StarlineProbesConfig, StarlineSegment,
};
pub use runtime_state::{StarlineSessionSnapshot, TpsSample};
pub use store::{
    FileStarlineSettingsStore, InMemoryStarlineSettingsStore, StarlineSettingsScopeInfo,
    StarlineSettingsStore,
};

/// Built-in generation-reloadable plugin delivering native Starline pills, popovers, and `/starline`.
#[derive(Clone)]
pub struct StarlinePlugin {
    config: StarlineConfig,
    store: Option<Arc<dyn StarlineSettingsStore>>,
    runtime_state: Arc<runtime_state::StarlineRuntimeState>,
    #[cfg(feature = "ratatui")]
    pub(crate) ui_state: Arc<tui::state::StarlineUiState>,
}

impl Default for StarlinePlugin {
    fn default() -> Self {
        Self::new(StarlineConfig::default())
    }
}

impl StarlinePlugin {
    /// Creates a pure in-memory [`StarlinePlugin`] with no external persistence attached.
    pub fn new(config: StarlineConfig) -> Self {
        Self::with_optional_store(config, None)
    }

    /// Creates a [`StarlinePlugin`] backed by an external [`StarlineSettingsStore`] adapter.
    pub fn with_store(config: StarlineConfig, store: Arc<dyn StarlineSettingsStore>) -> Self {
        Self::with_optional_store(config, Some(store))
    }

    /// Loads effective starline settings from `store` and creates a store-backed [`StarlinePlugin`].
    pub fn from_store(store: Arc<dyn StarlineSettingsStore>) -> Result<Self, String> {
        let raw = store.get_effective()?;
        let config = StarlineConfig::from_settings(raw.as_ref());
        Ok(Self::with_store(config, store))
    }

    fn with_optional_store(
        config: StarlineConfig,
        store: Option<Arc<dyn StarlineSettingsStore>>,
    ) -> Self {
        let runtime_state = Arc::new(runtime_state::StarlineRuntimeState::new());
        #[cfg(feature = "ratatui")]
        let ui_state = Arc::new(tui::state::StarlineUiState::new(
            config.clone(),
            Arc::clone(&runtime_state),
        ));
        Self {
            config,
            store,
            runtime_state,
            #[cfg(feature = "ratatui")]
            ui_state,
        }
    }

    pub fn config(&self) -> &StarlineConfig {
        &self.config
    }

    pub fn session_snapshot(&self) -> StarlineSessionSnapshot {
        self.runtime_state.snapshot()
    }

    fn active_config(&self) -> StarlineConfig {
        #[cfg(feature = "ratatui")]
        {
            self.ui_state.config()
        }
        #[cfg(not(feature = "ratatui"))]
        {
            self.config.clone()
        }
    }
}

#[pi_plugin::native_plugin(factory, ratatui, id = "starline")]
impl Plugin for StarlinePlugin {
    type Options = serde_json::Value;

    fn prepare(
        context: &PrepareContext,
        options: serde_json::Value,
    ) -> PrepareResult<Option<Self>> {
        let options_overlay = options.is_object().then_some(options);
        if let Some(store) = FileStarlineSettingsStore::from_env(context.env()) {
            let stored = store
                .get_effective()
                .map_err(pi_plugin::PrepareError::initialization)?;
            let merged = store::merge_settings_values(stored.as_ref(), options_overlay.as_ref());
            let mut config = StarlineConfig::from_settings(merged.as_ref());
            let explicit_enabled = merged
                .as_ref()
                .and_then(|value| value.get("enabled"))
                .and_then(serde_json::Value::as_bool);
            if explicit_enabled.is_none() {
                config.enabled = true;
            }
            return Ok(Some(Self::with_store(config, Arc::new(store))));
        }
        let mut config = StarlineConfig::from_settings(options_overlay.as_ref());
        let explicit_enabled = options_overlay
            .as_ref()
            .and_then(|value| value.get("enabled"))
            .and_then(serde_json::Value::as_bool);
        if explicit_enabled.is_none() {
            config.enabled = true;
        }
        Ok(Some(Self::new(config)))
    }

    fn register(&self, context: &mut RegisterContext<'_>) -> pi_plugin::Result<()> {
        #[cfg(feature = "ratatui")]
        {
            context.register_command_with_completions(
                Arc::new(command::StarlineCommand::new(
                    Arc::clone(&self.ui_state),
                    self.store.clone(),
                )),
                command::starline_completions(),
            )?;
        }
        #[cfg(not(feature = "ratatui"))]
        {
            context.register_command_with_completions(
                Arc::new(command::StarlineCommand::new(
                    self.config.clone(),
                    self.store.clone(),
                )),
                command::starline_completions(),
            )?;
        }
        Ok(())
    }

    async fn session_start(
        &self,
        context: &SessionPluginContext,
        _event: &SessionStartEvent,
    ) -> std::result::Result<(), PluginError> {
        let cfg = self.active_config();
        self.runtime_state.on_session_start(
            context.session.clone(),
            context.models.clone(),
            cfg.git_probe_enabled(),
            cfg.runtime_probe_enabled(),
        );
        Ok(())
    }

    async fn session_info_changed(
        &self,
        _context: &SessionPluginContext,
        event: &SessionInfoChangedEvent,
    ) -> std::result::Result<(), PluginError> {
        self.runtime_state
            .on_session_info_changed(event.name.clone());
        Ok(())
    }

    async fn model_select(
        &self,
        context: &SessionPluginContext,
        event: &ModelSelectEvent,
    ) -> std::result::Result<(), PluginError> {
        let thinking = context.models.thinking_level().ok().flatten();
        self.runtime_state.on_model_select(&event.model, thinking);
        Ok(())
    }

    async fn thinking_level_select(
        &self,
        _context: &SessionPluginContext,
        event: &ThinkingLevelSelectEvent,
    ) -> std::result::Result<(), PluginError> {
        self.runtime_state.on_thinking_select(event.level);
        Ok(())
    }

    async fn session_before_compact(
        &self,
        _context: &SessionPluginContext,
        _event: &SessionBeforeCompactEvent,
    ) -> std::result::Result<Option<SessionBeforeCompactResult>, PluginError> {
        self.runtime_state.on_compaction_start();
        Ok(None)
    }

    async fn session_compact(
        &self,
        context: &SessionPluginContext,
        _event: &SessionCompactEvent,
    ) -> std::result::Result<(), PluginError> {
        let usage = context.session.context_usage().ok().flatten();
        self.runtime_state.on_compaction_end(usage);
        Ok(())
    }

    async fn session_compact_failed(
        &self,
        _context: &SessionPluginContext,
        _event: &SessionCompactFailedEvent,
    ) -> std::result::Result<(), PluginError> {
        self.runtime_state.on_compaction_failed();
        Ok(())
    }

    async fn session_tree(
        &self,
        context: &SessionPluginContext,
        _event: &SessionTreeEvent,
    ) -> std::result::Result<(), PluginError> {
        self.runtime_state.on_session_tree(&context.session);
        Ok(())
    }

    async fn session_shutdown(
        &self,
        _context: &SessionPluginContext,
        _event: &SessionShutdownEvent,
    ) -> std::result::Result<(), PluginError> {
        self.runtime_state.on_session_shutdown();
        Ok(())
    }

    async fn agent_start(
        &self,
        _context: AgentPluginContext,
        _event: AgentStartEvent,
    ) -> std::result::Result<(), PluginError> {
        self.runtime_state
            .on_agent_start(runtime_state::now_epoch_ms());
        Ok(())
    }

    async fn message_end(
        &self,
        context: AgentPluginContext,
        event: MessageEndEvent,
    ) -> std::result::Result<MessageEndPatch, PluginError> {
        let usage = context.session.context_usage().ok().flatten();
        self.runtime_state
            .on_message_end(&event.message, usage, runtime_state::now_epoch_ms());
        Ok(MessageEndPatch::default())
    }

    async fn tool_execution_end(
        &self,
        context: AgentPluginContext,
        _event: ToolExecutionEndEvent,
    ) -> std::result::Result<(), PluginError> {
        let cfg = self.active_config();
        let cwd = context
            .session
            .directory()
            .ok()
            .map(|p| p.display().to_string());
        self.runtime_state
            .on_tool_execution_end(cwd.as_deref(), cfg.git_probe_enabled());
        Ok(())
    }

    async fn agent_settled(
        &self,
        context: AgentPluginContext,
        _event: AgentSettledEvent,
    ) -> std::result::Result<(), PluginError> {
        let cfg = self.active_config();
        let usage = context.session.context_usage().ok().flatten();
        let cwd = context
            .session
            .directory()
            .ok()
            .map(|p| p.display().to_string());
        self.runtime_state.on_agent_settled(
            usage,
            runtime_state::now_epoch_ms(),
            cwd.as_deref(),
            cfg.git_probe_enabled(),
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::probes::{detect_runtime_marker, parse_git_porcelain_v2, parse_runtime_version};
    use crate::runtime_state::{
        aggregate_entries_usage, parse_workspace_preset_from_header, read_fast_git_branch,
    };

    #[test]
    fn config_decodes_both_settings_and_legacy_starline_json_shapes() {
        let raw = serde_json::json!({
            "enabled": true,
            "icons": { "mode": "ascii" },
            "pill": { "segments": ["model", "git", "context", "unknown_ignored", "tps"] },
            "colors": { "model": "#ff8800" },
            "probes": { "git": true, "runtime": false, "gitPr": false }
        });
        let cfg = StarlineConfig::from_settings(Some(&raw));
        assert!(cfg.enabled);
        assert_eq!(cfg.icon_mode, StarlineIconMode::Ascii);
        assert_eq!(
            cfg.segments,
            vec![
                StarlineSegment::Model,
                StarlineSegment::Git,
                StarlineSegment::Context,
                StarlineSegment::Tps,
            ]
        );
        assert_eq!(cfg.color_override(StarlineSegment::Model), Some("#ff8800"));
        assert!(cfg.probes.git);
        assert!(!cfg.probes.runtime);
        assert!(!cfg.probes.git_pr);
    }

    #[test]
    fn default_config_is_disabled_so_stock_footer_remains_unchanged() {
        let cfg = StarlineConfig::default();
        assert!(!cfg.enabled);
        assert_eq!(cfg.icon_mode, StarlineIconMode::Nerd);
        assert!(!cfg.has_segment(StarlineSegment::Runtime));
        assert!(!cfg.git_probe_enabled());
        assert!(!cfg.runtime_probe_enabled());

        let enabled_default = StarlineConfig {
            enabled: true,
            ..StarlineConfig::default()
        };
        assert!(enabled_default.git_probe_enabled());
        assert!(
            !enabled_default.runtime_probe_enabled(),
            "runtime pill and probe are opt-in by default (matching JS pi-starline)"
        );

        let mut opted_in = enabled_default;
        opted_in.segments.push(StarlineSegment::Runtime);
        assert!(opted_in.runtime_probe_enabled());
    }

    #[test]
    fn porcelain_v2_parser_extracts_branch_ahead_behind_and_changes() {
        let sample = "\
# branch.oid 1234567890abcdef
# branch.head feat/starline
# branch.ab +3 -1
1 M. N... 100644 100644 100644 aaa bbb src/lib.rs
1 .M N... 100644 100644 100644 aaa bbb src/footer.rs
? notes.txt
";
        let snap = parse_git_porcelain_v2("/repo", sample);
        assert_eq!(snap.branch.as_deref(), Some("feat/starline"));
        assert_eq!(snap.ahead, 3);
        assert_eq!(snap.behind, 1);
        assert_eq!(snap.staged, 1);
        assert_eq!(snap.modified, 1);
        assert_eq!(snap.untracked, 1);
        assert_eq!(snap.dirty_count(), 3);
        assert_eq!(snap.changed_files.len(), 3);
        assert_eq!(snap.changed_files[0].path, "src/lib.rs");
        assert_eq!(snap.changed_files[2].status, "??");
    }

    #[test]
    fn runtime_marker_and_version_parser_detect_project_toolchains() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();
        let marker = detect_runtime_marker(dir.path()).expect("detect rust");
        assert_eq!(marker.kind, "rust");
        assert_eq!(
            parse_runtime_version("rustc 1.98.0 (abc 2026-01-01)").as_deref(),
            Some("1.98.0")
        );
        assert_eq!(
            parse_runtime_version("v22.14.0").as_deref(),
            Some("22.14.0")
        );
        assert_eq!(
            parse_runtime_version("go version go1.24.1 darwin/arm64").as_deref(),
            Some("1.24.1")
        );
    }

    #[test]
    fn in_memory_store_round_trips_sparse_patches() {
        let store = Arc::new(InMemoryStarlineSettingsStore::new());
        let patch = StarlineConfigPatch {
            enabled: Some(true),
            icon_mode: Some(StarlineIconMode::Ascii),
            ..Default::default()
        };
        store.patch_default(patch.to_json_value()).unwrap();
        let plugin = StarlinePlugin::from_store(store).unwrap();
        assert!(plugin.config().enabled);
        assert_eq!(plugin.config().icon_mode, StarlineIconMode::Ascii);
    }

    #[test]
    fn runtime_state_parses_workspace_preset_aggregates_usage_and_reads_git_head() {
        let header_json = serde_json::json!({
            "type": "session",
            "metadata": { "pi-rs.workspace-preset": "order-fullstack" }
        });
        let raw_header = serde_json::value::to_raw_value(&header_json).unwrap();
        assert_eq!(
            parse_workspace_preset_from_header(&raw_header).as_deref(),
            Some("order-fullstack")
        );

        let e1 = serde_json::value::to_raw_value(&serde_json::json!({
            "type": "message",
            "message": {
                "role": "assistant",
                "usage": {
                    "input": 600,
                    "output": 200,
                    "cacheRead": 400,
                    "cacheWrite": 0,
                    "totalTokens": 1200,
                    "cost": { "input": 0.01, "output": 0.02, "cacheRead": 0.001, "cacheWrite": 0.0, "total": 0.031 }
                }
            }
        }))
        .unwrap();
        let (usage, cache_rate) = aggregate_entries_usage(&[Arc::from(e1)]);
        assert_eq!(usage.input, 600);
        assert_eq!(usage.output, 200);
        assert_eq!(usage.cache_read, 400);
        assert!((usage.cost.total - 0.031).abs() < 1e-6);
        assert!((cache_rate.unwrap() - 40.0).abs() < 0.01);

        let dir = tempfile::tempdir().unwrap();
        let git_dir = dir.path().join(".git");
        std::fs::create_dir_all(&git_dir).unwrap();
        std::fs::write(git_dir.join("HEAD"), "ref: refs/heads/feat/clean-hooks\n").unwrap();
        assert_eq!(
            read_fast_git_branch(dir.path()).as_deref(),
            Some("feat/clean-hooks")
        );
    }
}
