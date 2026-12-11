use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde_json::{Map, Value};

use crate::{
    FeatureSettingsPatch, PackageSource, PermissionsSettings, SessionPreference, SettingsContext,
    SettingsDiagnostic, SettingsDiagnosticKind, SettingsError, SettingsScope, SettingsSnapshot,
    UiSettingUpdate, document, store,
};

const CONFIG_DIRECTORY: &str = ".pi";

#[derive(Default)]
struct ManagerState {
    last_valid: HashMap<PathBuf, Map<String, Value>>,
    diagnostics: Vec<SettingsDiagnostic>,
}

/// Deep settings Module shared by trust, package, and runtime adapters.
#[derive(Clone)]
pub struct SettingsManager {
    agent_dir: PathBuf,
    state: Arc<Mutex<ManagerState>>,
}

impl SettingsManager {
    pub fn new(agent_dir: impl Into<PathBuf>) -> Self {
        Self {
            agent_dir: agent_dir.into(),
            state: Arc::new(Mutex::new(ManagerState::default())),
        }
    }

    pub fn agent_dir(&self) -> &Path {
        &self.agent_dir
    }

    /// Reloads configured scopes and returns a generation-local immutable snapshot.
    /// When a workspace preset overlay is active (`context.workspace_overlay.is_some()`),
    /// `<cwd>/.pi/settings.json` is skipped and only `Global < Workspace` is merged;
    /// otherwise `Global < Project (when trusted)` is merged.
    /// A malformed file scope retains that path's last valid document.
    pub fn load(&self, context: &SettingsContext) -> SettingsSnapshot {
        let global_path = self.global_path();
        let (raw_global, mut diagnostics) = self.load_scope(SettingsScope::Global, &global_path);
        let project_path = self.project_path(&context.cwd);
        let has_workspace_overlay = context.workspace_overlay.is_some();
        let load_project = context.project_trusted && !has_workspace_overlay;
        let raw_project = if load_project {
            let (document, project_diagnostics) =
                self.load_scope(SettingsScope::Project, &project_path);
            diagnostics.extend(project_diagnostics);
            document
        } else {
            Map::new()
        };
        let raw_workspace = context
            .workspace_overlay
            .as_ref()
            .map(|overlay| overlay.settings.clone())
            .unwrap_or_default();
        let raw_effective = if has_workspace_overlay {
            document::deep_merge(&raw_global, &raw_workspace)
        } else {
            document::deep_merge(&raw_global, &raw_project)
        };

        let global = document::decode_values(
            &raw_global,
            Some((SettingsScope::Global, &global_path)),
            &mut diagnostics,
        );
        let project = document::decode_values(
            &raw_project,
            load_project.then_some((SettingsScope::Project, project_path.as_path())),
            &mut diagnostics,
        );
        let workspace = document::decode_values(
            &raw_workspace,
            context
                .workspace_overlay
                .as_ref()
                .map(|overlay| (SettingsScope::Workspace, overlay.path.as_path())),
            &mut diagnostics,
        );
        let mut effective = document::decode_values(&raw_effective, None, &mut diagnostics);
        let workspace_trust = raw_workspace
            .get("defaultProjectTrust")
            .and_then(Value::as_str)
            .and_then(crate::DefaultProjectTrust::parse_setting);
        effective.default_project_trust = workspace_trust.unwrap_or(global.default_project_trust);

        let overlay_permissions = if has_workspace_overlay {
            &workspace.permissions
        } else {
            &project.permissions
        };
        effective.permissions = PermissionsSettings {
            // Project settings may never escalate or override `defaultMode`; only
            // workspace presets (user-owned in `<agent_dir>/workspaces.json`) may
            // override global `defaultMode`.
            default_mode: workspace
                .permissions
                .default_mode
                .clone()
                .or_else(|| global.permissions.default_mode.clone()),
            deny: merge_unique_strings(&global.permissions.deny, &overlay_permissions.deny),
            ask: merge_unique_strings(&global.permissions.ask, &overlay_permissions.ask),
            allow: merge_unique_strings(&global.permissions.allow, &overlay_permissions.allow),
        };

        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .diagnostics
            .extend(diagnostics.iter().cloned());

        SettingsSnapshot {
            global,
            project,
            workspace,
            effective,
            raw_global,
            raw_project,
            raw_workspace,
            raw_effective,
            diagnostics,
            project_trusted: context.project_trusted,
        }
    }

    /// Persists one session preference while preserving unrelated document fields.
    pub fn set_session_preference(
        &self,
        preference: SessionPreference,
    ) -> Result<(), SettingsError> {
        let path = self.global_path();
        let result = match preference {
            SessionPreference::SteeringMode(mode) => store::replace_top_level(
                &path,
                "steeringMode",
                serde_json::to_value(mode).expect("queue mode serializes"),
            ),
            SessionPreference::FollowUpMode(mode) => store::replace_top_level(
                &path,
                "followUpMode",
                serde_json::to_value(mode).expect("queue mode serializes"),
            ),
            SessionPreference::AutoCompaction(enabled) => store::patch_object(
                &path,
                "compaction",
                Map::from_iter([("enabled".into(), Value::Bool(enabled))]),
            ),
            SessionPreference::AutoRetry(enabled) => store::patch_object(
                &path,
                "retry",
                Map::from_iter([("enabled".into(), Value::Bool(enabled))]),
            ),
        };
        self.record_write_outcome(SettingsScope::Global, path, result)
    }

    /// Persists one interactive UI setting while preserving all unrelated JSON fields.
    pub fn set_ui_setting(&self, update: UiSettingUpdate) -> Result<(), SettingsError> {
        let path = self.global_path();
        let result = match update {
            UiSettingUpdate::Theme(theme) => {
                store::set_or_remove_top_level(&path, "theme", theme.map(Value::String))
            }
            UiSettingUpdate::HideThinkingBlock(hidden) => {
                store::replace_top_level(&path, "hideThinkingBlock", Value::Bool(hidden))
            }
            UiSettingUpdate::OutputPad(pad) => {
                store::replace_top_level(&path, "outputPad", Value::from(u64::from(pad.min(1))))
            }
            UiSettingUpdate::PresentationDensity(density) => store::replace_top_level(
                &path,
                "presentationDensity",
                Value::String(density.as_str().into()),
            ),
            UiSettingUpdate::PresentationIconSet(icon_set) => store::replace_top_level(
                &path,
                "presentationIconSet",
                Value::String(icon_set.as_str().into()),
            ),
            UiSettingUpdate::EditorPaddingX(pad) => store::replace_top_level(
                &path,
                "editorPaddingX",
                Value::from(u64::from(pad.min(3))),
            ),
            UiSettingUpdate::PasteCollapseLines(lines) => store::replace_top_level(
                &path,
                "pasteCollapseLines",
                Value::from(u64::from(if lines == 0 { 0 } else { lines.clamp(2, 11) })),
            ),
            UiSettingUpdate::AutocompleteMaxVisible(max_visible) => store::replace_top_level(
                &path,
                "autocompleteMaxVisible",
                Value::from(u64::from(max_visible.clamp(3, 20))),
            ),
            UiSettingUpdate::QuietStartup(quiet) => {
                let value = match quiet {
                    crate::QuietStartupSetting::Off => Value::Bool(false),
                    crate::QuietStartupSetting::Header => Value::String("header".into()),
                    crate::QuietStartupSetting::All => Value::Bool(true),
                };
                store::replace_top_level(&path, "quietStartup", value)
            }
            UiSettingUpdate::ShowHardwareCursor(enabled) => {
                store::replace_top_level(&path, "showHardwareCursor", Value::Bool(enabled))
            }
            UiSettingUpdate::TuiMode(mode) => {
                store::replace_top_level(&path, "tuiMode", Value::String(mode.as_str().into()))
            }
            UiSettingUpdate::FullscreenExitOutput(output) => store::replace_top_level(
                &path,
                "fullscreenExitOutput",
                Value::String(output.as_str().into()),
            ),
            UiSettingUpdate::FullscreenScrollbar(scrollbar) => store::replace_top_level(
                &path,
                "fullscreenScrollbar",
                Value::String(scrollbar.as_str().into()),
            ),
            UiSettingUpdate::FullscreenCopyOnSelect(enabled) => {
                store::replace_top_level(&path, "fullscreenCopyOnSelect", Value::Bool(enabled))
            }
            UiSettingUpdate::TreeFilterMode(mode) => store::replace_top_level(
                &path,
                "treeFilterMode",
                Value::String(mode.as_str().into()),
            ),
            UiSettingUpdate::DoubleEscapeAction(action) => store::replace_top_level(
                &path,
                "doubleEscapeAction",
                Value::String(action.as_str().into()),
            ),
            UiSettingUpdate::MermaidMode(mode) => store::patch_object(
                &path,
                "markdown",
                Map::from_iter([("mermaid".into(), Value::String(mode.as_str().into()))]),
            ),
            UiSettingUpdate::DefaultModel { provider, model } => {
                store::replace_top_level(&path, "defaultProvider", Value::String(provider))
                    .and_then(|_| {
                        store::replace_top_level(&path, "defaultModel", Value::String(model))
                    })
            }
            UiSettingUpdate::EnabledModels(models) => store::set_or_remove_top_level(
                &path,
                "enabledModels",
                models.map(|items| Value::Array(items.into_iter().map(Value::String).collect())),
            ),
            UiSettingUpdate::DefaultThinkingLevel(level) => store::replace_top_level(
                &path,
                "defaultThinkingLevel",
                serde_json::to_value(level).expect("thinking level serializes"),
            ),
            UiSettingUpdate::ModelThinkingLevel { model_key, level } => {
                store::set_or_remove_nested_field(
                    &path,
                    "modelThinkingLevels",
                    &model_key,
                    level.map(|level| {
                        serde_json::to_value(level).expect("thinking level serializes")
                    }),
                )
            }
            UiSettingUpdate::ShowImages(enabled) => store::patch_object(
                &path,
                "terminal",
                Map::from_iter([("showImages".into(), Value::Bool(enabled))]),
            ),
            UiSettingUpdate::AutoResizeImages(enabled) => store::patch_object(
                &path,
                "images",
                Map::from_iter([("autoResize".into(), Value::Bool(enabled))]),
            ),
            UiSettingUpdate::BlockImages(blocked) => store::patch_object(
                &path,
                "images",
                Map::from_iter([("blockImages".into(), Value::Bool(blocked))]),
            ),
            UiSettingUpdate::EnableSkillCommands(enabled) => {
                store::replace_top_level(&path, "enableSkillCommands", Value::Bool(enabled))
            }
            UiSettingUpdate::DefaultProjectTrust(trust) => store::replace_top_level(
                &path,
                "defaultProjectTrust",
                Value::String(trust.as_str().into()),
            ),
            UiSettingUpdate::Transport(transport) => store::replace_top_level(
                &path,
                "transport",
                Value::String(transport.as_str().into()),
            ),
            UiSettingUpdate::SteeringMode(mode) => store::replace_top_level(
                &path,
                "steeringMode",
                serde_json::to_value(mode).expect("queue mode serializes"),
            ),
            UiSettingUpdate::FollowUpMode(mode) => store::replace_top_level(
                &path,
                "followUpMode",
                serde_json::to_value(mode).expect("queue mode serializes"),
            ),
            UiSettingUpdate::AutoCompaction(enabled) => store::patch_object(
                &path,
                "compaction",
                Map::from_iter([("enabled".into(), Value::Bool(enabled))]),
            ),
        };
        self.record_write_outcome(SettingsScope::Global, path, result)
    }

    /// Replaces the configured package list in one scope. The write is locked,
    /// based on the latest disk document, and preserves every unrelated field.
    pub fn replace_packages(
        &self,
        context: &SettingsContext,
        scope: SettingsScope,
        packages: &[PackageSource],
    ) -> Result<SettingsSnapshot, SettingsError> {
        let path = self.authorized_scope_path(context, scope)?;
        let value = serde_json::to_value(packages).map_err(|error| SettingsError::Encode {
            path: path.clone(),
            message: error.to_string(),
        })?;
        let result = store::replace_top_level(&path, "packages", value);
        self.record_write_outcome(scope, path, result)?;
        Ok(self.load(context))
    }

    /// Patches individual feature flags in one scope under the settings file lock.
    /// Unknown features, unedited flags and all other settings survive the write.
    pub fn patch_features(
        &self,
        context: &SettingsContext,
        scope: SettingsScope,
        patch: FeatureSettingsPatch,
    ) -> Result<SettingsSnapshot, SettingsError> {
        let path = self.authorized_scope_path(context, scope)?;
        if patch == FeatureSettingsPatch::default() {
            return Ok(self.load(context));
        }
        let value = serde_json::to_value(patch).map_err(|error| SettingsError::Encode {
            path: path.clone(),
            message: error.to_string(),
        })?;
        let Value::Object(fields) = value else {
            unreachable!("feature patches serialize as objects");
        };
        let result = store::patch_object(&path, "features", fields);
        self.record_write_outcome(scope, path, result)?;
        Ok(self.load(context))
    }

    /// Atomically patches one plugin's top-level namespace in global `settings.json`.
    ///
    /// - When `patch` is a JSON object, non-null keys are merged into `settings.<namespace>`
    ///   while keys set to `Value::Null` are removed from that object.
    /// - When `patch` is `Value::Null`, the top-level `<namespace>` key is removed.
    /// - Any other JSON value replaces `settings.<namespace>` verbatim.
    pub fn patch_plugin_namespace(
        &self,
        namespace: &str,
        patch: Value,
    ) -> Result<(), SettingsError> {
        self.patch_plugin_namespace_at_path(
            SettingsScope::Global,
            self.global_path(),
            namespace,
            patch,
        )
    }

    /// Atomically patches one plugin's top-level namespace in the requested scope.
    ///
    /// Writing to [`SettingsScope::Project`] requires project trust, and
    /// [`SettingsScope::Workspace`] is always read-only. Returns the freshly reloaded
    /// [`SettingsSnapshot`] after persisting.
    pub fn patch_plugin_namespace_in_scope(
        &self,
        context: &SettingsContext,
        scope: SettingsScope,
        namespace: &str,
        patch: Value,
    ) -> Result<SettingsSnapshot, SettingsError> {
        let path = self.authorized_scope_path(context, scope)?;
        self.patch_plugin_namespace_at_path(scope, path, namespace, patch)?;
        Ok(self.load(context))
    }

    fn patch_plugin_namespace_at_path(
        &self,
        scope: SettingsScope,
        path: PathBuf,
        namespace: &str,
        patch: Value,
    ) -> Result<(), SettingsError> {
        if namespace.trim().is_empty() {
            let error = SettingsError::InvalidDocument {
                path: path.clone(),
                message: "plugin settings namespace must not be empty".to_string(),
            };
            self.record_write_error(scope, &path, &error);
            return Err(error);
        }
        let result = match patch {
            Value::Null => store::set_or_remove_top_level(&path, namespace, None),
            Value::Object(incoming) => {
                let mut fields = Map::new();
                let mut removals = Vec::new();
                for (key, value) in incoming {
                    if value.is_null() {
                        removals.push(key);
                    } else {
                        fields.insert(key, value);
                    }
                }
                let removal_refs = removals.iter().map(String::as_str).collect::<Vec<_>>();
                store::patch_object_with_removals(&path, namespace, None, fields, &removal_refs)
            }
            other => store::replace_top_level(&path, namespace, other),
        };
        self.record_write_outcome(scope, path, result)
    }

    /// Atomically appends a rule to global `permissions.allow` under the settings file lock.
    ///
    /// Preserves all unrelated settings and existing `permissions` entries. Returns `Ok(true)`
    /// if the rule was added, or `Ok(false)` if an identical rule was already present.
    pub fn add_global_allow_permission_rule(&self, rule: &str) -> Result<bool, SettingsError> {
        let path = self.global_path();
        let trimmed = rule.trim();
        if trimmed.is_empty() {
            let error = SettingsError::InvalidDocument {
                path: path.clone(),
                message: "permission rule must not be empty".to_string(),
            };
            self.record_write_error(SettingsScope::Global, &path, &error);
            return Err(error);
        }
        match store::append_unique_nested_string_array(&path, "permissions", "allow", trimmed) {
            Ok((document, added)) => {
                self.record_write_outcome(SettingsScope::Global, path, Ok(document))?;
                Ok(added)
            }
            Err(error) => {
                self.record_write_error(SettingsScope::Global, &path, &error);
                Err(error)
            }
        }
    }

    pub fn drain_errors(&self) -> Vec<SettingsDiagnostic> {
        std::mem::take(
            &mut self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .diagnostics,
        )
    }

    fn authorized_scope_path(
        &self,
        context: &SettingsContext,
        scope: SettingsScope,
    ) -> Result<PathBuf, SettingsError> {
        match scope {
            SettingsScope::Global => Ok(self.global_path()),
            SettingsScope::Project if context.project_trusted => {
                Ok(self.project_path(&context.cwd))
            }
            SettingsScope::Project => Err(SettingsError::ProjectNotTrusted),
            SettingsScope::Workspace => Err(SettingsError::WorkspaceReadOnly),
        }
    }

    fn record_write_outcome(
        &self,
        scope: SettingsScope,
        path: PathBuf,
        result: Result<Map<String, Value>, SettingsError>,
    ) -> Result<(), SettingsError> {
        match result {
            Ok(document) => {
                self.state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .last_valid
                    .insert(path, document);
                Ok(())
            }
            Err(error) => {
                self.record_write_error(scope, &path, &error);
                Err(error)
            }
        }
    }

    fn load_scope(
        &self,
        scope: SettingsScope,
        path: &Path,
    ) -> (Map<String, Value>, Vec<SettingsDiagnostic>) {
        match document::read(path) {
            Ok(document) => {
                self.state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .last_valid
                    .insert(path.to_path_buf(), document.clone());
                (document, Vec::new())
            }
            Err(error) => {
                let diagnostic = SettingsDiagnostic {
                    scope,
                    path: path.to_path_buf(),
                    kind: match error {
                        SettingsError::InvalidDocument { .. } => SettingsDiagnosticKind::Parse,
                        _ => SettingsDiagnosticKind::Read,
                    },
                    message: error.to_string(),
                };
                let fallback = self
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .last_valid
                    .get(path)
                    .cloned()
                    .unwrap_or_default();
                (fallback, vec![diagnostic])
            }
        }
    }

    fn record_write_error(&self, scope: SettingsScope, path: &Path, error: &SettingsError) {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .diagnostics
            .push(SettingsDiagnostic {
                scope,
                path: path.to_path_buf(),
                kind: SettingsDiagnosticKind::Write,
                message: error.to_string(),
            });
    }

    pub fn global_path(&self) -> PathBuf {
        self.agent_dir.join("settings.json")
    }

    pub fn project_path(&self, cwd: &Path) -> PathBuf {
        cwd.join(CONFIG_DIRECTORY).join("settings.json")
    }
}

fn merge_unique_strings(base: &[String], overlay: &[String]) -> Vec<String> {
    let mut merged = Vec::with_capacity(base.len() + overlay.len());
    for entry in base.iter().chain(overlay.iter()) {
        if !merged.contains(entry) {
            merged.push(entry.clone());
        }
    }
    merged
}
