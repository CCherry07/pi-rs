//! Interactive and subcommand `/tidy` control surface backed by an optional [`crate::TidySettingsStore`]
//! and (when `features = ["ratatui"]`) [`crate::tui::settings_overlay::TidySettingsOverlay`].

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use pi_plugin::{
    Command, CommandContext, CommandError, CommandOutcome, CommandSpec, NoticeLevel, UiCompletion,
};

use crate::config::{TidyCollapseTurns, TidyConfig, TidyConfigPatch, TidyStyle};
use crate::store::{TidySettingsScopeInfo, TidySettingsStore, merge_settings_values};

/// Snapshot of one settings scope for `/tidy` commands and the interactive settings overlay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TidySettingsScopeEntry {
    pub(crate) info: TidySettingsScopeInfo,
    pub(crate) raw_namespace: Option<serde_json::Value>,
    pub(crate) base_config: TidyConfig,
    /// Map of camelCase setting key -> highest-precedence overriding scope label above this scope.
    pub(crate) shadowed_keys: BTreeMap<String, String>,
}

/// Resolved layered scopes and the selected target scope index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedTidyScopes {
    pub(crate) entries: Vec<TidySettingsScopeEntry>,
    pub(crate) initial_idx: usize,
}

impl ResolvedTidyScopes {
    pub(crate) fn active(&self) -> &TidySettingsScopeEntry {
        &self.entries[self.initial_idx]
    }
}

fn has_non_empty_namespace(value: Option<&serde_json::Value>) -> bool {
    match value {
        None | Some(serde_json::Value::Null) => false,
        Some(serde_json::Value::Object(map)) => !map.is_empty(),
        Some(_) => true,
    }
}

fn load_tidy_scope_entries(
    store: &dyn TidySettingsStore,
) -> Result<Vec<TidySettingsScopeEntry>, CommandError> {
    let mut scopes = store.scopes();
    if scopes.is_empty() {
        scopes.push(TidySettingsScopeInfo::writable("default", "default").with_default(true));
    }

    let mut raw_values = Vec::with_capacity(scopes.len());
    for scope in &scopes {
        let raw = store
            .get_in_scope(&scope.id)
            .map_err(CommandError::Execution)?;
        raw_values.push(raw);
    }

    let mut entries = Vec::with_capacity(scopes.len());
    let mut cumulative: Option<serde_json::Value> = None;
    for (idx, scope) in scopes.iter().enumerate() {
        cumulative = merge_settings_values(cumulative.as_ref(), raw_values[idx].as_ref());
        let base_config = TidyConfig::from_settings(cumulative.as_ref());
        let mut shadowed_keys = BTreeMap::new();
        for (higher_idx, higher_scope) in scopes.iter().enumerate().skip(idx + 1) {
            if let Some(serde_json::Value::Object(map)) = &raw_values[higher_idx] {
                for (key, value) in map {
                    if !value.is_null() {
                        shadowed_keys.insert(key.clone(), higher_scope.label.clone());
                    }
                }
            }
        }
        entries.push(TidySettingsScopeEntry {
            info: scope.clone(),
            raw_namespace: raw_values[idx].clone(),
            base_config,
            shadowed_keys,
        });
    }

    Ok(entries)
}

/// Resolves all available scopes and picks the target write scope:
/// - When `explicit_scope` is given, validates that it exists and is writable.
/// - Otherwise picks the highest-precedence writable scope that already defines a non-empty
///   tidy object, falling back to the store's default writable scope.
pub(crate) fn resolve_tidy_scopes(
    store: &dyn TidySettingsStore,
    explicit_scope: Option<&str>,
) -> Result<ResolvedTidyScopes, CommandError> {
    let entries = load_tidy_scope_entries(store)?;
    let initial_idx = if let Some(requested) = explicit_scope {
        let Some((idx, entry)) = entries
            .iter()
            .enumerate()
            .find(|(_, entry)| entry.info.id.eq_ignore_ascii_case(requested))
        else {
            let available = entries
                .iter()
                .map(|entry| entry.info.id.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            return Err(CommandError::InvalidArguments(format!(
                "unknown tidy settings scope `{requested}` (available: {available})"
            )));
        };
        if !entry.info.writable {
            return Err(CommandError::Execution(
                entry.info.unavailable_reason.clone().unwrap_or_else(|| {
                    format!("Settings scope `{}` is read-only", entry.info.label)
                }),
            ));
        }
        idx
    } else if let Some((idx, _)) = entries.iter().enumerate().rev().find(|(_, entry)| {
        entry.info.writable && has_non_empty_namespace(entry.raw_namespace.as_ref())
    }) {
        idx
    } else if let Some(idx) = entries
        .iter()
        .position(|entry| entry.info.writable && entry.info.is_default)
    {
        idx
    } else if let Some(idx) = entries.iter().position(|entry| entry.info.writable) {
        idx
    } else {
        return Err(CommandError::Execution(
            "No writable settings scope is available".into(),
        ));
    };

    Ok(ResolvedTidyScopes {
        entries,
        initial_idx,
    })
}

fn is_scope_prefix(scopes: &[TidySettingsScopeInfo], token: &str) -> bool {
    scopes
        .iter()
        .any(|scope| scope.id.eq_ignore_ascii_case(token))
        || matches!(
            token.to_ascii_lowercase().as_str(),
            "global" | "project" | "workspace"
        )
}

fn format_scope_target(info: &TidySettingsScopeInfo) -> Option<&str> {
    if let Some(location) = info.location.as_deref() {
        return Some(location);
    }
    if !info.id.eq_ignore_ascii_case("default") {
        return Some(info.label.as_str());
    }
    None
}

fn format_shadowed_override_note(
    shadowed_keys: &BTreeMap<String, String>,
    patch_json: &serde_json::Value,
) -> Option<String> {
    let serde_json::Value::Object(fields) = patch_json else {
        return None;
    };
    let mut by_scope: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for key in fields.keys() {
        if let Some(scope_label) = shadowed_keys.get(key) {
            by_scope
                .entry(scope_label.as_str())
                .or_default()
                .push(key.as_str());
        }
    }
    if by_scope.is_empty() {
        return None;
    }
    let parts = by_scope
        .into_iter()
        .map(|(scope, keys)| format!("{scope} overrides still apply for: {}", keys.join(", ")))
        .collect::<Vec<_>>();
    Some(parts.join("; "))
}

/// Ordered argument completions exposed to the TUI composer for `/tidy`.
pub(crate) fn tidy_completions() -> Vec<UiCompletion> {
    let item = |value: &str, label: &str, description: &str| UiCompletion {
        value: value.into(),
        label: label.into(),
        description: Some(description.into()),
    };
    vec![
        item(
            "settings",
            "settings",
            "Open the interactive pi-tidy settings popup",
        ),
        item(
            "settings global",
            "settings global",
            "Open tidy settings targeting global (~/.pi/agent/settings.json)",
        ),
        item(
            "settings project",
            "settings project",
            "Open tidy settings targeting this project (.pi/settings.json)",
        ),
        item(
            "global ",
            "global",
            "Target global settings (~/.pi/agent/settings.json)",
        ),
        item(
            "project ",
            "project",
            "Target this project's settings (.pi/settings.json)",
        ),
        item("turn ", "turn", "Toggle a turn's folded process"),
        item("turn last", "last", "Toggle the most recent turn"),
        item("status", "status", "Show active pi-tidy configuration"),
        item("on", "on", "Enable pi-tidy presentation"),
        item("off", "off", "Disable pi-tidy presentation"),
        item("style ", "style", "Choose rail or frame edge style"),
        item(
            "style rail",
            "rail",
            "Top and bottom horizontal rules (default)",
        ),
        item("style frame", "frame", "Rounded box borders"),
        item("turns ", "turns", "Whole-turn folding mode"),
        item(
            "turns afterRun",
            "afterRun",
            "Fold turns after the run settles",
        ),
        item("turns live", "live", "Fold turns while streaming"),
        item("turns off", "off", "Disable whole-turn folding"),
        item("group ", "group", "Toggle consecutive tool-call grouping"),
        item("group on", "on", "Enable tool grouping"),
        item("group off", "off", "Disable tool grouping"),
        item("icons ", "icons", "Toggle Nerd Font icons"),
        item("icons on", "on", "Enable Nerd Font icons"),
        item("icons off", "off", "Disable Nerd Font icons"),
        item("bash ", "bash", "Toggle bash syntax highlighting"),
        item("bash on", "on", "Enable bash highlighting"),
        item("bash off", "off", "Disable bash highlighting"),
        item("diff ", "diff", "Toggle side-by-side split diffs"),
        item("diff on", "on", "Enable split diffs"),
        item("diff off", "off", "Disable split diffs"),
        item(
            "markdown ",
            "markdown",
            "Toggle Markdown write/read previews",
        ),
        item("markdown on", "on", "Enable Markdown previews"),
        item("markdown off", "off", "Disable Markdown previews"),
        item(
            "latex ",
            "latex",
            "Toggle LaTeX previews and bare math rendering",
        ),
        item("latex on", "on", "Enable LaTeX rendering"),
        item("latex off", "off", "Disable LaTeX rendering"),
        item("metrics ", "metrics", "Toggle reply TTFT and tok/s metrics"),
        item("metrics on", "on", "Enable reply metrics"),
        item("metrics off", "off", "Disable reply metrics"),
        item("swatches ", "swatches", "Toggle inline color swatches"),
        item("swatches on", "on", "Enable hex/rgb/hsl swatches"),
        item("swatches off", "off", "Disable hex/rgb/hsl swatches"),
        item(
            "messages ",
            "messages",
            "Toggle framed compaction/branch/shell/custom messages",
        ),
        item("messages on", "on", "Enable framed messages"),
        item("messages off", "off", "Disable framed messages"),
        item("copy ", "copy", "Toggle cleanCopy chrome stripping"),
        item("copy on", "on", "Enable cleanCopy"),
        item("copy off", "off", "Disable cleanCopy"),
    ]
}

#[derive(Clone)]
pub(crate) struct TidyCommand {
    #[cfg(not(feature = "ratatui"))]
    config: TidyConfig,
    #[cfg(feature = "ratatui")]
    ui_state: Arc<crate::tui::state::TidyUiState>,
    store: Option<Arc<dyn TidySettingsStore>>,
}

impl TidyCommand {
    #[cfg(feature = "ratatui")]
    pub(crate) fn new(
        ui_state: Arc<crate::tui::state::TidyUiState>,
        store: Option<Arc<dyn TidySettingsStore>>,
    ) -> Self {
        Self { ui_state, store }
    }

    #[cfg(not(feature = "ratatui"))]
    pub(crate) fn new(config: TidyConfig, store: Option<Arc<dyn TidySettingsStore>>) -> Self {
        Self { config, store }
    }

    fn current_config(&self) -> TidyConfig {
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

#[async_trait]
impl Command for TidyCommand {
    fn spec(&self) -> CommandSpec {
        CommandSpec {
            name: "tidy".into(),
            description: "Configure tidy frames, tool-group folding, and bash highlighting".into(),
            argument_hint: Some(
                "[global|project] [settings|status|on|off|style rail|frame|group on|off|icons on|off|bash on|off|messages on|off|copy on|off|turn [number|last]]"
                    .into(),
            ),
        }
    }

    async fn execute(
        &self,
        context: CommandContext,
        arguments: String,
    ) -> Result<CommandOutcome, CommandError> {
        let result = self.run(&context, &arguments).await;
        if let Err(error) = &result
            && !matches!(error, CommandError::Aborted)
        {
            let _ = context.ui.notify(NoticeLevel::Error, error.to_string());
        }
        result
    }
}

impl TidyCommand {
    async fn run(
        &self,
        context: &CommandContext,
        arguments: &str,
    ) -> Result<CommandOutcome, CommandError> {
        if context.signal().is_aborted() {
            return Err(CommandError::Aborted);
        }
        let tokens: Vec<&str> = arguments.split_whitespace().collect();
        let scopes = self
            .store
            .as_deref()
            .map(TidySettingsStore::scopes)
            .unwrap_or_default();
        let (explicit_scope, rest) = match tokens.as_slice() {
            [first, tail @ ..] if is_scope_prefix(&scopes, first) => (Some(*first), tail),
            slice => (None, slice),
        };
        match rest {
            [] => {
                if explicit_scope.is_some() {
                    return self.open_interactive_settings(context, explicit_scope).await;
                }
                #[cfg(feature = "ratatui")]
                if self
                    .ui_state
                    .launcher()
                    .is_some_and(pi_plugin::ratatui::TuiOverlayLauncher::is_available)
                {
                    return self.open_interactive_settings(context, None).await;
                }
                let message = self.build_status_message(None).await?;
                context.ui.notify(NoticeLevel::Info, message)?;
                Ok(CommandOutcome::Handled)
            }
            ["status"] => {
                let message = self.build_status_message(explicit_scope).await?;
                context.ui.notify(NoticeLevel::Info, message)?;
                Ok(CommandOutcome::Handled)
            }
            ["settings"] => self.open_interactive_settings(context, explicit_scope).await,
            ["settings", scope] if explicit_scope.is_none() => {
                self.open_interactive_settings(context, Some(*scope)).await
            }
            ["on"] => {
                self.apply_patch(
                    context,
                    explicit_scope,
                    TidyConfigPatch {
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
                    TidyConfigPatch {
                        enabled: Some(false),
                        ..Default::default()
                    },
                    true,
                )
                .await
            }
            ["style", value] => {
                let style = TidyStyle::parse(value).ok_or_else(|| {
                    CommandError::InvalidArguments("usage: /tidy [global|project] style <rail|frame>".into())
                })?;
                self.apply_patch(
                    context,
                    explicit_scope,
                    TidyConfigPatch {
                        style: Some(style),
                        ..Default::default()
                    },
                    true,
                )
                .await
            }
            ["group", value] => {
                let enabled = parse_toggle(value, "usage: /tidy [global|project] group <on|off>")?;
                self.apply_patch(
                    context,
                    explicit_scope,
                    TidyConfigPatch {
                        group_tools: Some(enabled),
                        ..Default::default()
                    },
                    true,
                )
                .await
            }
            ["icons", value] => {
                let enabled = parse_toggle(value, "usage: /tidy [global|project] icons <on|off>")?;
                self.apply_patch(
                    context,
                    explicit_scope,
                    TidyConfigPatch {
                        icons: Some(enabled),
                        ..Default::default()
                    },
                    true,
                )
                .await
            }
            ["bash", value] => {
                let enabled = parse_toggle(value, "usage: /tidy [global|project] bash <on|off>")?;
                self.apply_patch(
                    context,
                    explicit_scope,
                    TidyConfigPatch {
                        highlight_bash: Some(enabled),
                        ..Default::default()
                    },
                    true,
                )
                .await
            }
            ["messages", value] => {
                let enabled =
                    parse_toggle(value, "usage: /tidy [global|project] messages <on|off>")?;
                self.apply_patch(
                    context,
                    explicit_scope,
                    TidyConfigPatch {
                        frame_messages: Some(enabled),
                        ..Default::default()
                    },
                    true,
                )
                .await
            }
            ["turns", value] => {
                let mode = TidyCollapseTurns::parse(value).ok_or_else(|| {
                    CommandError::InvalidArguments(
                        "usage: /tidy [global|project] turns <afterRun|live|off>".into(),
                    )
                })?;
                self.apply_patch(
                    context,
                    explicit_scope,
                    TidyConfigPatch {
                        collapse_turns: Some(mode),
                        ..Default::default()
                    },
                    true,
                )
                .await
            }
            ["diff", value] => {
                let enabled = parse_toggle(value, "usage: /tidy [global|project] diff <on|off>")?;
                self.apply_patch(
                    context,
                    explicit_scope,
                    TidyConfigPatch {
                        split_diff: Some(enabled),
                        ..Default::default()
                    },
                    true,
                )
                .await
            }
            ["markdown", value] => {
                let enabled =
                    parse_toggle(value, "usage: /tidy [global|project] markdown <on|off>")?;
                self.apply_patch(
                    context,
                    explicit_scope,
                    TidyConfigPatch {
                        render_markdown: Some(enabled),
                        ..Default::default()
                    },
                    true,
                )
                .await
            }
            ["latex", value] => {
                let enabled = parse_toggle(value, "usage: /tidy [global|project] latex <on|off>")?;
                self.apply_patch(
                    context,
                    explicit_scope,
                    TidyConfigPatch {
                        render_latex: Some(enabled),
                        ..Default::default()
                    },
                    true,
                )
                .await
            }
            ["metrics", value] => {
                let enabled =
                    parse_toggle(value, "usage: /tidy [global|project] metrics <on|off>")?;
                self.apply_patch(
                    context,
                    explicit_scope,
                    TidyConfigPatch {
                        reply_metrics: Some(enabled),
                        ..Default::default()
                    },
                    true,
                )
                .await
            }
            ["swatches", value] => {
                let enabled =
                    parse_toggle(value, "usage: /tidy [global|project] swatches <on|off>")?;
                self.apply_patch(
                    context,
                    explicit_scope,
                    TidyConfigPatch {
                        hex_swatches: Some(enabled),
                        ..Default::default()
                    },
                    true,
                )
                .await
            }
            ["turn"] | ["turn", _] if explicit_scope.is_some() => Err(
                CommandError::InvalidArguments(
                    "turn folding is session-local and does not take a settings scope; use /tidy turn [number|last]"
                        .into(),
                ),
            ),
            ["turn"] => self.toggle_turn(context, None),
            ["turn", arg] => {
                let ord = if arg.eq_ignore_ascii_case("last") {
                    None
                } else {
                    let parsed = arg.parse::<usize>().ok().filter(|&n| n >= 1).ok_or_else(|| {
                        CommandError::InvalidArguments(format!(
                            "Usage: /tidy turn [number|last] (got `{arg}`)"
                        ))
                    })?;
                    Some(parsed)
                };
                self.toggle_turn(context, ord)
            }
            ["copy", value] => {
                let enabled = parse_toggle(value, "usage: /tidy [global|project] copy <on|off>")?;
                self.apply_patch(
                    context,
                    explicit_scope,
                    TidyConfigPatch {
                        clean_copy: Some(enabled),
                        ..Default::default()
                    },
                    true,
                )
                .await
            }
            _ => Err(CommandError::InvalidArguments(
                "usage: /tidy [global|project] [settings|status|on|off|style rail|frame|group on|off|icons on|off|bash on|off|messages on|off|copy on|off|turn [number|last]]"
                    .into(),
            )),
        }
    }

    async fn build_status_message(
        &self,
        explicit_scope: Option<&str>,
    ) -> Result<String, CommandError> {
        let Some(store) = self.store.clone() else {
            if let Some(scope_name) = explicit_scope {
                return Err(CommandError::Execution(format!(
                    "No settings store is configured for scope `{scope_name}`"
                )));
            }
            return Ok(format_status(&self.current_config()));
        };
        let requested = explicit_scope.map(str::to_string);
        let entries = tokio::task::spawn_blocking(move || load_tidy_scope_entries(store.as_ref()))
            .await
            .map_err(|error| {
                CommandError::Execution(format!("Tidy status task failed: {error}"))
            })??;
        if let Some(scope_name) = requested {
            let Some(entry) = entries
                .iter()
                .find(|entry| entry.info.id.eq_ignore_ascii_case(&scope_name))
            else {
                let available = entries
                    .iter()
                    .map(|entry| entry.info.id.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                return Err(CommandError::InvalidArguments(format!(
                    "unknown tidy settings scope `{scope_name}` (available: {available})"
                )));
            };
            let scope_tag = match entry.info.location.as_deref() {
                Some(loc) => format!("{} ({loc})", entry.info.label),
                None => entry.info.label.clone(),
            };
            let suffix = if !has_non_empty_namespace(entry.raw_namespace.as_ref()) {
                " [no explicit tidy keys]"
            } else {
                ""
            };
            return Ok(format!(
                "[scope: {scope_tag}{suffix}] {}",
                format_status(&entry.base_config)
            ));
        }

        let base = format_status(&self.current_config());
        let active_override_scopes = entries
            .iter()
            .filter(|entry| {
                !entry.info.is_default && has_non_empty_namespace(entry.raw_namespace.as_ref())
            })
            .map(|entry| entry.info.label.as_str())
            .collect::<Vec<_>>();
        if active_override_scopes.is_empty() {
            Ok(base)
        } else {
            Ok(format!(
                "{base} | overrides={}",
                active_override_scopes.join(",")
            ))
        }
    }

    #[cfg(feature = "ratatui")]
    fn toggle_turn(
        &self,
        context: &CommandContext,
        ordinal: Option<usize>,
    ) -> Result<CommandOutcome, CommandError> {
        if !self.ui_state.is_tui_active() {
            return Err(CommandError::Execution(
                "/tidy turn requires an interactive TUI".into(),
            ));
        }
        match self.ui_state.toggle_turn_by_ordinal(ordinal) {
            Ok(msg) => {
                context.ui.notify(NoticeLevel::Info, msg)?;
                Ok(CommandOutcome::Handled)
            }
            Err(err) => Err(CommandError::Execution(err)),
        }
    }

    #[cfg(not(feature = "ratatui"))]
    fn toggle_turn(
        &self,
        _context: &CommandContext,
        _ordinal: Option<usize>,
    ) -> Result<CommandOutcome, CommandError> {
        Err(CommandError::Execution(
            "/tidy turn requires an interactive TUI".into(),
        ))
    }

    #[cfg(feature = "ratatui")]
    async fn open_interactive_settings(
        &self,
        context: &CommandContext,
        explicit_scope: Option<&str>,
    ) -> Result<CommandOutcome, CommandError> {
        let resolved = if let Some(store) = self.store.clone() {
            let requested = explicit_scope.map(str::to_string);
            Some(
                tokio::task::spawn_blocking(move || {
                    resolve_tidy_scopes(store.as_ref(), requested.as_deref())
                })
                .await
                .map_err(|error| {
                    CommandError::Execution(format!("Tidy settings task failed: {error}"))
                })??,
            )
        } else {
            if let Some(scope_name) = explicit_scope {
                return Err(CommandError::Execution(format!(
                    "No settings store is configured for scope `{scope_name}`"
                )));
            }
            None
        };

        let Some(launcher) = self.ui_state.launcher().filter(|l| l.is_available()) else {
            return Err(CommandError::Execution(
                "/tidy settings requires an interactive TUI; use /tidy [global|project] style|group|icons|bash|messages|copy or edit settings.json"
                    .into(),
            ));
        };
        let overlay = match resolved {
            Some(resolved) => crate::tui::settings_overlay::TidySettingsOverlay::from_scopes(
                Arc::clone(&self.ui_state),
                resolved,
            ),
            None => crate::tui::settings_overlay::TidySettingsOverlay::new(
                Arc::clone(&self.ui_state),
                Some("in-memory (not persisted)".to_string()),
            ),
        };
        let Some(outcome) = launcher
            .run_overlay(overlay, context.signal().clone())
            .await?
        else {
            return Ok(CommandOutcome::Handled);
        };
        if outcome.patch.is_empty() {
            context
                .ui
                .notify(NoticeLevel::Info, "Tidy settings unchanged")?;
            return Ok(CommandOutcome::Handled);
        }
        self.apply_patch(
            context,
            outcome.target_scope.as_deref(),
            outcome.patch,
            outcome.needs_reload,
        )
        .await
    }

    #[cfg(not(feature = "ratatui"))]
    async fn open_interactive_settings(
        &self,
        _context: &CommandContext,
        explicit_scope: Option<&str>,
    ) -> Result<CommandOutcome, CommandError> {
        if let Some(requested) = explicit_scope {
            let Some(store) = self.store.clone() else {
                return Err(CommandError::Execution(format!(
                    "No settings store is configured for scope `{requested}`"
                )));
            };
            let requested = requested.to_string();
            tokio::task::spawn_blocking(move || {
                resolve_tidy_scopes(store.as_ref(), Some(&requested))
            })
            .await
            .map_err(|error| {
                CommandError::Execution(format!("Tidy settings task failed: {error}"))
            })??;
        }
        Err(CommandError::Execution(
            "/tidy settings requires an interactive TUI; use /tidy [global|project] style|group|icons|bash|messages|copy or edit settings.json"
                .into(),
        ))
    }

    async fn apply_patch(
        &self,
        context: &CommandContext,
        explicit_scope: Option<&str>,
        patch: TidyConfigPatch,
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
                    "Tidy settings updated (in-memory only; no settings store attached)",
                )?;
                return Ok(CommandOutcome::Handled);
            }
            #[cfg(not(feature = "ratatui"))]
            {
                let _ = (patch, reload);
                return Err(CommandError::Execution(
                    "No settings store is configured for /tidy persistence".into(),
                ));
            }
        };

        let json_patch = patch.to_json_patch();
        let requested = explicit_scope.map(str::to_string);
        context.session.id()?;
        let (target_info, shadowed_note, effective_after) =
            tokio::task::spawn_blocking(move || -> Result<_, CommandError> {
                let resolved = resolve_tidy_scopes(store.as_ref(), requested.as_deref())?;
                let target = resolved.active();
                let shadowed_note =
                    format_shadowed_override_note(&target.shadowed_keys, &json_patch);
                store
                    .patch_in_scope(&target.info.id, json_patch)
                    .map_err(CommandError::Execution)?;
                let effective_after = store.get_effective().map_err(CommandError::Execution)?;
                Ok((target.info.clone(), shadowed_note, effective_after))
            })
            .await
            .map_err(|error| {
                CommandError::Execution(format!("Tidy settings task failed: {error}"))
            })??;

        #[cfg(feature = "ratatui")]
        if let Some(effective_val) = effective_after.as_ref() {
            self.ui_state
                .set_config(TidyConfig::from_settings(Some(effective_val)));
        } else {
            self.ui_state.with_config_mut(|cfg| cfg.apply_patch(&patch));
        }
        #[cfg(not(feature = "ratatui"))]
        let _ = effective_after;

        let target_suffix = format_scope_target(&target_info)
            .map(|loc| format!(" to {loc}"))
            .unwrap_or_default();
        let override_suffix = shadowed_note
            .map(|note| format!("; {note}"))
            .unwrap_or_default();

        if !reload {
            context.ui.notify(
                NoticeLevel::Info,
                format!("Tidy settings saved{target_suffix}{override_suffix}"),
            )?;
            return Ok(CommandOutcome::Handled);
        }

        if context.signal().is_aborted() {
            return Err(CommandError::Execution(format!(
                "Tidy settings saved{target_suffix}, but reload was cancelled; run /reload to apply"
            )));
        }
        let replacement = context.session.reload().await.map_err(|error| {
            CommandError::Execution(format!(
                "Tidy settings saved{target_suffix}, but reload failed: {error}"
            ))
        })?;
        let message = if let Some(enabled) = patch.enabled {
            format!(
                "Tidy {} (saved{target_suffix} and reloaded){override_suffix}",
                if enabled { "enabled" } else { "disabled" }
            )
        } else {
            format!("Tidy settings saved{target_suffix} and reloaded{override_suffix}")
        };
        replacement.ui.notify(NoticeLevel::Info, message)?;
        Ok(CommandOutcome::Handled)
    }
}

fn parse_toggle(value: &str, usage: &str) -> Result<bool, CommandError> {
    match value.trim().to_ascii_lowercase().as_str() {
        "on" | "true" | "1" | "yes" => Ok(true),
        "off" | "false" | "0" | "no" => Ok(false),
        _ => Err(CommandError::InvalidArguments(usage.into())),
    }
}

fn format_status(config: &TidyConfig) -> String {
    let flag = |b: bool| if b { "on" } else { "off" };
    format!(
        "Tidy {} — style={} | collapseTurns={} | groupTools={} | icons={} | highlightBash={} (lines={}) | writeLines={} | splitDiff={} | renderMarkdown={} | renderLatex={} | cleanCopy={}",
        if config.enabled { "active" } else { "paused" },
        config.style.as_str(),
        config.collapse_turns.as_str(),
        flag(config.group_tools),
        flag(config.icons),
        flag(config.highlight_bash),
        config.bash_result_lines,
        config.write_lines,
        flag(config.split_diff),
        flag(config.render_markdown),
        flag(config.render_latex),
        flag(config.clean_copy),
    )
}
