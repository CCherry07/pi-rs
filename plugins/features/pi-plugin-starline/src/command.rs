//! Interactive and subcommand `/starline` control surface backed by an optional
//! [`crate::StarlineSettingsStore`] and (when `features = ["ratatui"]`)
//! [`crate::tui::overlays::StarlineSettingsOverlay`] / [`crate::tui::overlays::PillPopoverOverlay`].

use std::sync::Arc;

use async_trait::async_trait;
use pi_plugin::{
    Command, CommandContext, CommandError, CommandOutcome, CommandSpec, NoticeLevel, UiCompletion,
};

use crate::config::{StarlineConfig, StarlineConfigPatch, StarlineIconMode, StarlineSegment};
use crate::store::{StarlineSettingsScopeInfo, StarlineSettingsStore};

pub(crate) fn starline_completions() -> Vec<UiCompletion> {
    let item = |value: &str, label: &str, description: &str| UiCompletion {
        value: value.into(),
        label: label.into(),
        description: Some(description.into()),
    };
    vec![
        item(
            "settings",
            "settings",
            "Open the interactive Starline settings panel",
        ),
        item("on", "on", "Enable native Starline pill footer"),
        item("off", "off", "Disable native Starline pill footer"),
        item("status", "status", "Show active Starline configuration"),
        item("icons ", "icons", "Switch icon mode (nerd|ascii)"),
        item("icons nerd", "nerd", "Powerline caps and Nerd Font icons"),
        item("icons ascii", "ascii", "ASCII pill brackets and symbols"),
        item(
            "context",
            "context",
            "Open the Context usage breakdown popover",
        ),
        item("git", "git", "Open the Git working-tree status popover"),
        item(
            "queue",
            "queue",
            "Open the Steering/Follow-up queue popover",
        ),
        item(
            "subagents",
            "subagents",
            "Open the Subagents activity popover",
        ),
        item("tps", "tps", "Open the Throughput (tok/s) history popover"),
        item("model", "model", "Switch active model"),
        item("thinking", "thinking", "Switch thinking level"),
        item("tree", "tree", "Browse session tree"),
        item(
            "global ",
            "global",
            "Target global settings (~/.pi/agent/settings.json)",
        ),
        item(
            "project ",
            "project",
            "Target project settings (.pi/settings.json)",
        ),
    ]
}

fn resolve_target_scope(
    store: &dyn StarlineSettingsStore,
    explicit_scope: Option<&str>,
) -> Result<StarlineSettingsScopeInfo, CommandError> {
    let mut scopes = store.scopes();
    if scopes.is_empty() {
        scopes.push(StarlineSettingsScopeInfo::writable("default", "default").with_default(true));
    }
    if let Some(requested) = explicit_scope {
        let Some(info) = scopes
            .iter()
            .find(|s| s.id.eq_ignore_ascii_case(requested))
            .cloned()
        else {
            let available = scopes
                .iter()
                .map(|s| s.id.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            return Err(CommandError::InvalidArguments(format!(
                "unknown starline settings scope `{requested}` (available: {available})"
            )));
        };
        if !info.writable {
            return Err(CommandError::Execution(
                info.unavailable_reason
                    .unwrap_or_else(|| format!("Settings scope `{}` is read-only", info.label)),
            ));
        }
        return Ok(info);
    }
    for scope in scopes.iter().rev() {
        if scope.writable
            && let Ok(Some(serde_json::Value::Object(map))) = store.get_in_scope(&scope.id)
            && !map.is_empty()
        {
            return Ok(scope.clone());
        }
    }
    scopes
        .iter()
        .find(|s| s.writable && s.is_default)
        .or_else(|| scopes.iter().find(|s| s.writable))
        .cloned()
        .ok_or_else(|| CommandError::Execution("No writable settings scope is available".into()))
}

#[derive(Clone)]
pub(crate) struct StarlineCommand {
    #[cfg(not(feature = "ratatui"))]
    config: StarlineConfig,
    #[cfg(feature = "ratatui")]
    ui_state: Arc<crate::tui::state::StarlineUiState>,
    store: Option<Arc<dyn StarlineSettingsStore>>,
}

impl StarlineCommand {
    #[cfg(feature = "ratatui")]
    pub(crate) fn new(
        ui_state: Arc<crate::tui::state::StarlineUiState>,
        store: Option<Arc<dyn StarlineSettingsStore>>,
    ) -> Self {
        Self { ui_state, store }
    }

    #[cfg(not(feature = "ratatui"))]
    pub(crate) fn new(
        config: StarlineConfig,
        store: Option<Arc<dyn StarlineSettingsStore>>,
    ) -> Self {
        Self { config, store }
    }

    fn current_config(&self) -> StarlineConfig {
        #[cfg(feature = "ratatui")]
        {
            self.ui_state.config()
        }
        #[cfg(not(feature = "ratatui"))]
        {
            self.config.clone()
        }
    }

    async fn apply_patch(
        &self,
        context: &CommandContext,
        explicit_scope: Option<&str>,
        patch: StarlineConfigPatch,
        reload: bool,
    ) -> Result<CommandOutcome, CommandError> {
        let Some(store) = self.store.clone() else {
            if let Some(scope_name) = explicit_scope {
                return Err(CommandError::Execution(format!(
                    "No settings store is configured for scope `{scope_name}`"
                )));
            }
            #[cfg(feature = "ratatui")]
            {
                self.ui_state.with_config_mut(|cfg| cfg.apply_patch(&patch));
                context.ui.notify(
                    NoticeLevel::Info,
                    "Starline settings updated (in-memory only; no settings store attached)",
                )?;
                return Ok(CommandOutcome::Handled);
            }
            #[cfg(not(feature = "ratatui"))]
            {
                let _ = (patch, reload);
                return Err(CommandError::Execution(
                    "No settings store is configured for /starline persistence".into(),
                ));
            }
        };

        let json_patch = patch.to_json_value();
        let requested = explicit_scope.map(str::to_string);
        context.session.id()?;
        let (target_info, effective_after) =
            tokio::task::spawn_blocking(move || -> Result<_, CommandError> {
                let target = resolve_target_scope(store.as_ref(), requested.as_deref())?;
                store
                    .patch_in_scope(&target.id, json_patch)
                    .map_err(CommandError::Execution)?;
                let effective = store.get_effective().map_err(CommandError::Execution)?;
                Ok((target, effective))
            })
            .await
            .map_err(|err| {
                CommandError::Execution(format!("Starline settings task failed: {err}"))
            })??;

        #[cfg(feature = "ratatui")]
        if let Some(val) = effective_after.as_ref() {
            self.ui_state
                .set_config(StarlineConfig::from_settings(Some(val)));
        } else {
            self.ui_state.with_config_mut(|cfg| cfg.apply_patch(&patch));
        }
        #[cfg(not(feature = "ratatui"))]
        let _ = effective_after;

        let target_suffix = target_info
            .location
            .as_deref()
            .map(|loc| format!(" to {loc}"))
            .unwrap_or_default();

        if !reload {
            context.ui.notify(
                NoticeLevel::Info,
                format!("Starline settings saved{target_suffix}"),
            )?;
            return Ok(CommandOutcome::Handled);
        }

        if context.signal().is_aborted() {
            return Err(CommandError::Execution(format!(
                "Starline settings saved{target_suffix}, but reload was cancelled; run /reload to apply"
            )));
        }
        let replacement = context.session.reload().await.map_err(|err| {
            CommandError::Execution(format!(
                "Starline settings saved{target_suffix}, but reload failed: {err}"
            ))
        })?;
        let message = if let Some(enabled) = patch.enabled {
            format!(
                "Starline {} (saved{target_suffix} and reloaded)",
                if enabled { "enabled" } else { "disabled" }
            )
        } else {
            format!("Starline settings saved{target_suffix} and reloaded")
        };
        replacement.ui.notify(NoticeLevel::Info, message)?;
        Ok(CommandOutcome::Handled)
    }

    #[cfg(feature = "ratatui")]
    async fn open_settings_overlay(
        &self,
        context: &CommandContext,
        explicit_scope: Option<&str>,
    ) -> Result<CommandOutcome, CommandError> {
        let (target_scope, scope_label) = if let Some(store) = self.store.clone() {
            let requested = explicit_scope.map(str::to_string);
            let info = tokio::task::spawn_blocking(move || {
                resolve_target_scope(store.as_ref(), requested.as_deref())
            })
            .await
            .map_err(|err| {
                CommandError::Execution(format!("Starline settings task failed: {err}"))
            })??;
            let label = match info.location.as_deref() {
                Some(loc) => format!("{} · {loc}", info.label),
                None => info.label.clone(),
            };
            (Some(info.id), label)
        } else {
            if let Some(scope_name) = explicit_scope {
                return Err(CommandError::Execution(format!(
                    "No settings store is configured for scope `{scope_name}`"
                )));
            }
            (None, "in-memory".to_string())
        };

        let Some(launcher) = self.ui_state.launcher().filter(|l| l.is_available()) else {
            return Err(CommandError::Execution(
                "/starline settings requires an interactive TUI; use /starline on|off|icons nerd|ascii|status"
                    .into(),
            ));
        };
        let overlay = crate::tui::overlays::StarlineSettingsOverlay::new(
            Arc::clone(&self.ui_state),
            target_scope,
            scope_label,
        );
        let Some(outcome) = launcher
            .run_overlay(overlay, context.signal().clone())
            .await?
        else {
            return Ok(CommandOutcome::Handled);
        };
        if outcome.patch.is_empty() {
            context
                .ui
                .notify(NoticeLevel::Info, "Starline settings unchanged")?;
            return Ok(CommandOutcome::Handled);
        }
        self.apply_patch(
            context,
            outcome.target_scope.as_deref(),
            outcome.patch,
            true,
        )
        .await
    }

    #[cfg(not(feature = "ratatui"))]
    async fn open_settings_overlay(
        &self,
        _context: &CommandContext,
        _explicit_scope: Option<&str>,
    ) -> Result<CommandOutcome, CommandError> {
        Err(CommandError::Execution(
            "/starline settings requires an interactive TUI; use /starline on|off|icons nerd|ascii|status"
                .into(),
        ))
    }

    #[cfg(feature = "ratatui")]
    async fn open_pill_popover(
        &self,
        context: &CommandContext,
        segment: StarlineSegment,
    ) -> Result<CommandOutcome, CommandError> {
        let Some(launcher) = self.ui_state.launcher().filter(|l| l.is_available()) else {
            return Err(CommandError::Execution(format!(
                "/starline {} requires an interactive TUI",
                segment.as_str()
            )));
        };
        let (anchor_x, anchor_y) = self.ui_state.anchor_for_segment(segment);
        let (abort, signal) = pi_core::AbortHandle::new();
        let overlay = crate::tui::overlays::PillPopoverOverlay::new(
            Arc::clone(&self.ui_state),
            segment,
            anchor_x,
            anchor_y,
        )
        .with_abort(abort);
        let parent_signal = context.signal().clone();
        tokio::select! {
            result = launcher.run_overlay(overlay, signal) => {
                let _ = result?;
            }
            _ = parent_signal.wait() => {}
        }
        Ok(CommandOutcome::Handled)
    }

    #[cfg(not(feature = "ratatui"))]
    async fn open_pill_popover(
        &self,
        _context: &CommandContext,
        segment: StarlineSegment,
    ) -> Result<CommandOutcome, CommandError> {
        Err(CommandError::Execution(format!(
            "/starline {} requires an interactive TUI",
            segment.as_str()
        )))
    }
}

#[async_trait]
impl Command for StarlineCommand {
    fn spec(&self) -> CommandSpec {
        CommandSpec {
            name: "starline".to_string(),
            description: "Configure the native Starship-style pill footer and inspect pill popovers"
                .to_string(),
            argument_hint: Some(
                "[global|project] [settings|on|off|status|icons nerd|ascii|model|thinking|context|git|queue|subagents|tps]"
                    .to_string(),
            ),
        }
    }

    async fn execute(
        &self,
        context: CommandContext,
        arguments: String,
    ) -> Result<CommandOutcome, CommandError> {
        let context = &context;
        let tokens: Vec<&str> = arguments.split_whitespace().collect();
        let (explicit_scope, rest) = match tokens.as_slice() {
            [first, tail @ ..]
                if matches!(
                    first.to_ascii_lowercase().as_str(),
                    "global" | "project" | "workspace"
                ) =>
            {
                (Some(*first), tail)
            }
            other => (None, other),
        };

        let lowered: Vec<String> = rest.iter().map(|t| t.to_ascii_lowercase()).collect();
        let refs: Vec<&str> = lowered.iter().map(String::as_str).collect();

        match refs.as_slice() {
            [] | ["settings"] => self.open_settings_overlay(context, explicit_scope).await,
            ["settings", scope] => self.open_settings_overlay(context, Some(scope)).await,
            ["on"] => {
                self.apply_patch(
                    context,
                    explicit_scope,
                    StarlineConfigPatch {
                        enabled: Some(true),
                        ..Default::default()
                    },
                    true,
                )
                .await
            }
            ["off"] => {
                self.apply_patch(
                    context,
                    explicit_scope,
                    StarlineConfigPatch {
                        enabled: Some(false),
                        ..Default::default()
                    },
                    true,
                )
                .await
            }
            ["status"] => {
                let cfg = self.current_config();
                let segs = cfg
                    .segments
                    .iter()
                    .map(|s| s.as_str())
                    .collect::<Vec<_>>()
                    .join(",");
                context.ui.notify(
                    NoticeLevel::Info,
                    format!(
                        "Starline {} — icons={} | gitProbe={} | runtimeProbe={} | segments=[{segs}]",
                        if cfg.enabled { "active" } else { "disabled" },
                        cfg.icon_mode.as_str(),
                        if cfg.probes.git { "on" } else { "off" },
                        if cfg.probes.runtime { "on" } else { "off" },
                    ),
                )?;
                Ok(CommandOutcome::Handled)
            }
            ["icons", mode_str] => {
                let mode = StarlineIconMode::parse(mode_str).ok_or_else(|| {
                    CommandError::InvalidArguments(
                        "usage: /starline [global|project] icons <nerd|ascii>".into(),
                    )
                })?;
                self.apply_patch(
                    context,
                    explicit_scope,
                    StarlineConfigPatch {
                        icon_mode: Some(mode),
                        ..Default::default()
                    },
                    true,
                )
                .await
            }
            ["context"] => self.open_pill_popover(context, StarlineSegment::Context).await,
            ["git"] => self.open_pill_popover(context, StarlineSegment::Git).await,
            ["queue"] => self.open_pill_popover(context, StarlineSegment::Queue).await,
            ["subagents"] => {
                self.open_pill_popover(context, StarlineSegment::Subagents)
                    .await
            }
            ["tps"] => self.open_pill_popover(context, StarlineSegment::Tps).await,
            ["model"] => self.open_pill_popover(context, StarlineSegment::Model).await,
            ["thinking"] => {
                self.open_pill_popover(context, StarlineSegment::Thinking)
                    .await
            }
            ["tree"] => {
                context
                    .ui
                    .notify(NoticeLevel::Info, "Tip: run /tree or click the tree pill")?;
                Ok(CommandOutcome::Handled)
            }
            _ => Err(CommandError::InvalidArguments(
                "usage: /starline [global|project] [settings|on|off|status|icons nerd|ascii|model|thinking|context|git|queue|subagents|tps]"
                    .into(),
            )),
        }
    }
}
