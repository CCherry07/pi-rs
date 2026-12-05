use std::fs;
use std::path::Path;

use serde::de::DeserializeOwned;
use serde_json::{Map, Value};

use crate::{
    BranchSummarySettings, CompactionSettings, DefaultProjectTrust, DoubleEscapeActionSetting,
    FeatureSettings, FullscreenExitOutputSetting, FullscreenScrollbarSetting, ImageSettings,
    MarkdownSettings, MermaidModeSetting, PackageSource, PresentationDensitySetting,
    PresentationIconSetSetting, ProviderRetrySettings, QueueModeSetting, QuietStartupSetting,
    RetrySettings, SettingsDiagnostic, SettingsDiagnosticKind, SettingsError, SettingsScope,
    SettingsValues, TerminalSettings, ThinkingBudgetsSettings, ThinkingLevelSetting, TidySettings,
    TidyStyleSetting, TransportSetting, TreeFilterModeSetting, TuiModeSetting,
};

pub(crate) fn read(path: &Path) -> Result<Map<String, Value>, SettingsError> {
    let content = match fs::read_to_string(path) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Map::new()),
        Err(source) => {
            return Err(SettingsError::Io {
                operation: "read",
                path: path.to_path_buf(),
                source,
            });
        }
    };
    let value: Value =
        serde_json::from_str(&content).map_err(|error| SettingsError::InvalidDocument {
            path: path.to_path_buf(),
            message: error.to_string(),
        })?;
    value
        .as_object()
        .cloned()
        .ok_or_else(|| SettingsError::InvalidDocument {
            path: path.to_path_buf(),
            message: "top-level value must be an object".to_string(),
        })
}

pub(crate) fn deep_merge(
    base: &Map<String, Value>,
    overrides: &Map<String, Value>,
) -> Map<String, Value> {
    let mut merged = base.clone();
    for (key, value) in overrides {
        let value = match (base.get(key), value) {
            (Some(Value::Object(base)), Value::Object(overrides)) => {
                Value::Object(deep_merge(base, overrides))
            }
            _ => value.clone(),
        };
        merged.insert(key.clone(), value);
    }
    merged
}

pub(crate) fn decode_values(
    document: &Map<String, Value>,
    origin: Option<(SettingsScope, &Path)>,
    diagnostics: &mut Vec<SettingsDiagnostic>,
) -> SettingsValues {
    let compaction_tokens = crate::CompactionTokenSettings::decode(document);
    SettingsValues {
        features: decode_features(document, origin, diagnostics),
        codemode: decode_codemode(document, origin, diagnostics),
        tidy: decode_tidy(document, origin, diagnostics),
        default_provider: optional_string(document, "defaultProvider", origin, diagnostics),
        default_model: optional_string(document, "defaultModel", origin, diagnostics),
        model_thinking_levels: optional_object(
            document,
            "modelThinkingLevels",
            origin,
            diagnostics,
        )
        .map(|levels| {
            levels
                .keys()
                .filter_map(|key| {
                    optional_enum(
                        levels,
                        key,
                        origin,
                        diagnostics,
                        ThinkingLevelSetting::parse_setting,
                    )
                    .map(|level| (key.clone(), level))
                })
                .collect()
        })
        .unwrap_or_default(),
        default_thinking_level: optional_enum(
            document,
            "defaultThinkingLevel",
            origin,
            diagnostics,
            ThinkingLevelSetting::parse_setting,
        ),
        transport: optional_enum(
            document,
            "transport",
            origin,
            diagnostics,
            TransportSetting::parse_setting,
        )
        .unwrap_or_default(),
        steering_mode: queue_mode(document, "steeringMode", origin, diagnostics),
        follow_up_mode: queue_mode(document, "followUpMode", origin, diagnostics),
        compaction: decode_compaction(document, &compaction_tokens, origin, diagnostics),
        compaction_tokens,
        branch_summary: decode_branch_summary(document, origin, diagnostics),
        retry: decode_retry(document, origin, diagnostics),
        default_project_trust: optional_enum(
            document,
            "defaultProjectTrust",
            origin,
            diagnostics,
            DefaultProjectTrust::parse_setting,
        )
        .unwrap_or_default(),
        shell_path: optional_string(document, "shellPath", origin, diagnostics),
        shell_command_prefix: optional_string(document, "shellCommandPrefix", origin, diagnostics),
        npm_command: optional_string_list(document, "npmCommand", origin, diagnostics),
        packages: package_list(document, origin, diagnostics),
        extensions: string_list(document, "extensions", origin, diagnostics),
        skills: string_list(document, "skills", origin, diagnostics),
        prompts: string_list(document, "prompts", origin, diagnostics),
        themes: string_list(document, "themes", origin, diagnostics),
        theme: optional_string(document, "theme", origin, diagnostics),
        hide_thinking_block: optional_bool(document, "hideThinkingBlock", origin, diagnostics)
            .unwrap_or(false),
        external_editor: optional_string(document, "externalEditor", origin, diagnostics),
        output_pad: optional_u64(document, "outputPad", origin, diagnostics)
            .filter(|value| *value == 0)
            .map_or(1, |value| value as u8),
        presentation_density: optional_enum(
            document,
            "presentationDensity",
            origin,
            diagnostics,
            PresentationDensitySetting::parse_setting,
        )
        .unwrap_or_default(),
        presentation_icon_set: optional_enum(
            document,
            "presentationIconSet",
            origin,
            diagnostics,
            PresentationIconSetSetting::parse_setting,
        )
        .unwrap_or_default(),
        editor_padding_x: optional_u64(document, "editorPaddingX", origin, diagnostics)
            .map_or(0, |value| value.min(3) as u8),
        autocomplete_max_visible: optional_u64(
            document,
            "autocompleteMaxVisible",
            origin,
            diagnostics,
        )
        .map_or(5, |value| value.clamp(3, 20) as u8),
        quiet_startup: decode_quiet_startup(document, origin, diagnostics),
        show_hardware_cursor: optional_bool(document, "showHardwareCursor", origin, diagnostics),
        tui_mode: optional_enum(
            document,
            "tuiMode",
            origin,
            diagnostics,
            TuiModeSetting::parse_setting,
        )
        .unwrap_or_default(),
        fullscreen_exit_output: optional_enum(
            document,
            "fullscreenExitOutput",
            origin,
            diagnostics,
            FullscreenExitOutputSetting::parse_setting,
        )
        .unwrap_or_default(),
        fullscreen_scrollbar: optional_enum(
            document,
            "fullscreenScrollbar",
            origin,
            diagnostics,
            FullscreenScrollbarSetting::parse_setting,
        )
        .unwrap_or_default(),
        fullscreen_copy_on_select: optional_bool(
            document,
            "fullscreenCopyOnSelect",
            origin,
            diagnostics,
        )
        .unwrap_or(true),
        tree_filter_mode: optional_enum(
            document,
            "treeFilterMode",
            origin,
            diagnostics,
            TreeFilterModeSetting::parse_setting,
        )
        .unwrap_or_default(),
        double_escape_action: optional_enum(
            document,
            "doubleEscapeAction",
            origin,
            diagnostics,
            DoubleEscapeActionSetting::parse_setting,
        )
        .unwrap_or_default(),
        markdown: decode_markdown(document, origin, diagnostics),
        terminal: decode_terminal(document, origin, diagnostics),
        enable_skill_commands: optional_bool(document, "enableSkillCommands", origin, diagnostics)
            .unwrap_or(true),
        enabled_models: optional_string_list(document, "enabledModels", origin, diagnostics),
        default_tools: optional_string_list(document, "defaultTools", origin, diagnostics),
        thinking_budgets: decode_thinking_budgets(document, origin, diagnostics),
        session_dir: optional_string(document, "sessionDir", origin, diagnostics),
        http_proxy: optional_string(document, "httpProxy", origin, diagnostics),
        http_idle_timeout_ms: timeout_ms(
            document,
            "httpIdleTimeoutMs",
            300_000,
            origin,
            diagnostics,
        ),
        websocket_connect_timeout_ms: optional_timeout_ms(
            document,
            "websocketConnectTimeoutMs",
            origin,
            diagnostics,
        ),
        images: decode_images(document, origin, diagnostics),
    }
}

fn decode_quiet_startup(
    document: &Map<String, Value>,
    origin: Option<(SettingsScope, &Path)>,
    diagnostics: &mut Vec<SettingsDiagnostic>,
) -> QuietStartupSetting {
    let Some(value) = document.get("quietStartup") else {
        return QuietStartupSetting::Off;
    };
    if let Some(enabled) = value.as_bool() {
        return if enabled {
            QuietStartupSetting::All
        } else {
            QuietStartupSetting::Off
        };
    }
    if value.as_str() == Some("header") {
        return QuietStartupSetting::Header;
    }
    invalid(
        origin,
        format!("unsupported quietStartup value {value}"),
        diagnostics,
    );
    QuietStartupSetting::Off
}

fn decode_markdown(
    document: &Map<String, Value>,
    origin: Option<(SettingsScope, &Path)>,
    diagnostics: &mut Vec<SettingsDiagnostic>,
) -> MarkdownSettings {
    let defaults = MarkdownSettings::default();
    let Some(object) = optional_object(document, "markdown", origin, diagnostics) else {
        return defaults;
    };
    MarkdownSettings {
        code_block_indent: optional_string(object, "codeBlockIndent", origin, diagnostics)
            .unwrap_or(defaults.code_block_indent),
        mermaid: optional_enum(
            object,
            "mermaid",
            origin,
            diagnostics,
            MermaidModeSetting::parse_setting,
        )
        .unwrap_or(defaults.mermaid),
    }
}

fn decode_terminal(
    document: &Map<String, Value>,
    origin: Option<(SettingsScope, &Path)>,
    diagnostics: &mut Vec<SettingsDiagnostic>,
) -> TerminalSettings {
    let defaults = TerminalSettings::default();
    let Some(object) = optional_object(document, "terminal", origin, diagnostics) else {
        return defaults;
    };
    TerminalSettings {
        show_images: optional_bool(object, "showImages", origin, diagnostics)
            .unwrap_or(defaults.show_images),
        image_width_cells: optional_u64(object, "imageWidthCells", origin, diagnostics)
            .and_then(|value| u16::try_from(value.max(1)).ok())
            .unwrap_or(defaults.image_width_cells),
    }
}

fn decode_codemode(
    document: &Map<String, Value>,
    origin: Option<(SettingsScope, &Path)>,
    diagnostics: &mut Vec<SettingsDiagnostic>,
) -> crate::CodemodeSettings {
    let defaults = crate::CodemodeSettings::default();
    let Some(object) = optional_object(document, "codemode", origin, diagnostics) else {
        return defaults;
    };
    let mode = match optional_string(object, "mode", origin, diagnostics).as_deref() {
        Some("only") => crate::CodemodeModeSetting::Only,
        _ => crate::CodemodeModeSetting::On,
    };
    let inline_budget = optional_u64(object, "inlineBudget", origin, diagnostics)
        .and_then(|budget| usize::try_from(budget).ok())
        .unwrap_or(defaults.inline_budget);
    crate::CodemodeSettings {
        mode,
        inline_budget,
    }
}

fn decode_features(
    document: &Map<String, Value>,
    origin: Option<(SettingsScope, &Path)>,
    diagnostics: &mut Vec<SettingsDiagnostic>,
) -> FeatureSettings {
    let defaults = FeatureSettings::default();
    let Some(object) = optional_object(document, "features", origin, diagnostics) else {
        return defaults;
    };
    FeatureSettings {
        hashline: optional_bool(object, "hashline", origin, diagnostics)
            .unwrap_or(defaults.hashline),
        memory: optional_bool(object, "memory", origin, diagnostics).unwrap_or(defaults.memory),
        subagents: optional_bool(object, "subagents", origin, diagnostics)
            .unwrap_or(defaults.subagents),
        schedule: optional_bool(object, "schedule", origin, diagnostics)
            .unwrap_or(defaults.schedule),
        skills: optional_bool(object, "skills", origin, diagnostics).unwrap_or(defaults.skills),
        prompt_templates: optional_bool(object, "promptTemplates", origin, diagnostics)
            .unwrap_or(defaults.prompt_templates),
        session_transfer: optional_bool(object, "sessionTransfer", origin, diagnostics)
            .unwrap_or(defaults.session_transfer),
        tidy: optional_bool(object, "tidy", origin, diagnostics).unwrap_or(defaults.tidy),
    }
}

fn decode_tidy(
    document: &Map<String, Value>,
    origin: Option<(SettingsScope, &Path)>,
    diagnostics: &mut Vec<SettingsDiagnostic>,
) -> TidySettings {
    let defaults = TidySettings::default();
    let object = optional_object(document, "tidy", origin, diagnostics)
        .or_else(|| optional_object(document, "toolbox", origin, diagnostics));
    let Some(object) = object else {
        return defaults;
    };
    TidySettings {
        style: optional_enum(
            object,
            "style",
            origin,
            diagnostics,
            TidyStyleSetting::parse_setting,
        )
        .unwrap_or(defaults.style),
        icons: optional_bool(object, "icons", origin, diagnostics).unwrap_or(defaults.icons),
        group_tools: optional_bool(object, "groupTools", origin, diagnostics)
            .unwrap_or(defaults.group_tools),
        always_show_tools: optional_string_list(object, "alwaysShowTools", origin, diagnostics)
            .unwrap_or(defaults.always_show_tools),
        highlight_bash: optional_bool(object, "highlightBash", origin, diagnostics)
            .unwrap_or(defaults.highlight_bash),
        bash_result_lines: optional_u64(object, "bashResultLines", origin, diagnostics)
            .map(|value| usize::try_from(value).unwrap_or(usize::MAX).clamp(1, 50))
            .unwrap_or(defaults.bash_result_lines),
        write_preview_lines: optional_u64(object, "writePreviewLines", origin, diagnostics)
            .map(|value| usize::try_from(value).unwrap_or(usize::MAX).clamp(1, 50))
            .unwrap_or(defaults.write_preview_lines),
        render_markdown_read: optional_bool(object, "renderMarkdownRead", origin, diagnostics)
            .unwrap_or(defaults.render_markdown_read),
        show_duration: optional_bool(object, "showDuration", origin, diagnostics)
            .unwrap_or(defaults.show_duration),
        frame_messages: optional_bool(object, "frameMessages", origin, diagnostics)
            .unwrap_or(defaults.frame_messages),
        clean_copy: optional_bool(object, "cleanCopy", origin, diagnostics)
            .unwrap_or(defaults.clean_copy),
    }
}

fn decode_compaction(
    document: &Map<String, Value>,
    tokens: &crate::CompactionTokenSettings,
    origin: Option<(SettingsScope, &Path)>,
    diagnostics: &mut Vec<SettingsDiagnostic>,
) -> CompactionSettings {
    let defaults = CompactionSettings::default();
    let Some(object) = optional_object(document, "compaction", origin, diagnostics) else {
        return defaults;
    };
    CompactionSettings {
        enabled: optional_bool(object, "enabled", origin, diagnostics).unwrap_or(defaults.enabled),
        reserve_tokens: tokens
            .reserve_tokens(defaults.reserve_tokens, None)
            .unwrap_or_else(|error| {
                invalid(origin, error.to_string(), diagnostics);
                defaults.reserve_tokens
            }),
        keep_recent_tokens: tokens
            .keep_recent_tokens(defaults.keep_recent_tokens, None)
            .unwrap_or_else(|error| {
                invalid(origin, error.to_string(), diagnostics);
                defaults.keep_recent_tokens
            }),
    }
}

fn decode_branch_summary(
    document: &Map<String, Value>,
    origin: Option<(SettingsScope, &Path)>,
    diagnostics: &mut Vec<SettingsDiagnostic>,
) -> BranchSummarySettings {
    let defaults = BranchSummarySettings::default();
    let Some(object) = optional_object(document, "branchSummary", origin, diagnostics) else {
        return defaults;
    };
    BranchSummarySettings {
        reserve_tokens: optional_u64(object, "reserveTokens", origin, diagnostics)
            .unwrap_or(defaults.reserve_tokens),
        skip_prompt: optional_bool(object, "skipPrompt", origin, diagnostics)
            .unwrap_or(defaults.skip_prompt),
    }
}

fn decode_retry(
    document: &Map<String, Value>,
    origin: Option<(SettingsScope, &Path)>,
    diagnostics: &mut Vec<SettingsDiagnostic>,
) -> RetrySettings {
    let defaults = RetrySettings::default();
    let Some(object) = optional_object(document, "retry", origin, diagnostics) else {
        return defaults;
    };
    let provider = optional_object(object, "provider", origin, diagnostics).map_or(
        defaults.provider,
        |provider| ProviderRetrySettings {
            timeout_ms: optional_u64(provider, "timeoutMs", origin, diagnostics),
            max_retries: optional_u32(provider, "maxRetries", origin, diagnostics),
            max_retry_delay_ms: optional_u64(provider, "maxRetryDelayMs", origin, diagnostics)
                .unwrap_or(defaults.provider.max_retry_delay_ms),
        },
    );
    RetrySettings {
        enabled: optional_bool(object, "enabled", origin, diagnostics).unwrap_or(defaults.enabled),
        max_retries: optional_u32(object, "maxRetries", origin, diagnostics)
            .unwrap_or(defaults.max_retries),
        base_delay_ms: optional_u64(object, "baseDelayMs", origin, diagnostics)
            .unwrap_or(defaults.base_delay_ms),
        provider,
    }
}

fn decode_thinking_budgets(
    document: &Map<String, Value>,
    origin: Option<(SettingsScope, &Path)>,
    diagnostics: &mut Vec<SettingsDiagnostic>,
) -> Option<ThinkingBudgetsSettings> {
    optional_object(document, "thinkingBudgets", origin, diagnostics).map(|object| {
        ThinkingBudgetsSettings {
            minimal: optional_u64(object, "minimal", origin, diagnostics),
            low: optional_u64(object, "low", origin, diagnostics),
            medium: optional_u64(object, "medium", origin, diagnostics),
            high: optional_u64(object, "high", origin, diagnostics),
        }
    })
}

fn decode_images(
    document: &Map<String, Value>,
    origin: Option<(SettingsScope, &Path)>,
    diagnostics: &mut Vec<SettingsDiagnostic>,
) -> ImageSettings {
    let defaults = ImageSettings::default();
    let Some(object) = optional_object(document, "images", origin, diagnostics) else {
        return defaults;
    };
    ImageSettings {
        auto_resize: optional_bool(object, "autoResize", origin, diagnostics)
            .unwrap_or(defaults.auto_resize),
        block_images: optional_bool(object, "blockImages", origin, diagnostics)
            .unwrap_or(defaults.block_images),
    }
}

fn queue_mode(
    document: &Map<String, Value>,
    key: &str,
    origin: Option<(SettingsScope, &Path)>,
    diagnostics: &mut Vec<SettingsDiagnostic>,
) -> QueueModeSetting {
    optional_enum(
        document,
        key,
        origin,
        diagnostics,
        QueueModeSetting::parse_setting,
    )
    .unwrap_or_default()
}

fn package_list(
    document: &Map<String, Value>,
    origin: Option<(SettingsScope, &Path)>,
    diagnostics: &mut Vec<SettingsDiagnostic>,
) -> Vec<PackageSource> {
    let Some(value) = document.get("packages") else {
        return Vec::new();
    };
    let Some(entries) = value.as_array() else {
        invalid(origin, "packages must be an array", diagnostics);
        return Vec::new();
    };
    entries
        .iter()
        .enumerate()
        .filter_map(|(index, value)| match decode::<PackageSource>(value) {
            Some(package) if !package.source().trim().is_empty() => Some(package),
            _ => {
                invalid(
                    origin,
                    format!("packages[{index}] must be a non-empty package source"),
                    diagnostics,
                );
                None
            }
        })
        .collect()
}

fn string_list(
    document: &Map<String, Value>,
    key: &str,
    origin: Option<(SettingsScope, &Path)>,
    diagnostics: &mut Vec<SettingsDiagnostic>,
) -> Vec<String> {
    optional_string_list(document, key, origin, diagnostics).unwrap_or_default()
}

fn optional_string_list(
    document: &Map<String, Value>,
    key: &str,
    origin: Option<(SettingsScope, &Path)>,
    diagnostics: &mut Vec<SettingsDiagnostic>,
) -> Option<Vec<String>> {
    let value = document.get(key)?;
    let Some(entries) = value.as_array() else {
        invalid(
            origin,
            format!("{key} must be an array of strings"),
            diagnostics,
        );
        return None;
    };
    let mut strings = Vec::with_capacity(entries.len());
    for entry in entries {
        let Some(entry) = entry.as_str() else {
            invalid(
                origin,
                format!("{key} must contain only strings"),
                diagnostics,
            );
            return None;
        };
        strings.push(entry.to_string());
    }
    Some(strings)
}

fn optional_string(
    document: &Map<String, Value>,
    key: &str,
    origin: Option<(SettingsScope, &Path)>,
    diagnostics: &mut Vec<SettingsDiagnostic>,
) -> Option<String> {
    let value = document.get(key)?;
    match value.as_str() {
        Some(value) => Some(value.to_string()),
        None => {
            invalid(origin, format!("{key} must be a string"), diagnostics);
            None
        }
    }
}

fn optional_bool(
    document: &Map<String, Value>,
    key: &str,
    origin: Option<(SettingsScope, &Path)>,
    diagnostics: &mut Vec<SettingsDiagnostic>,
) -> Option<bool> {
    let value = document.get(key)?;
    match value.as_bool() {
        Some(value) => Some(value),
        None => {
            invalid(origin, format!("{key} must be a boolean"), diagnostics);
            None
        }
    }
}

fn optional_u64(
    document: &Map<String, Value>,
    key: &str,
    origin: Option<(SettingsScope, &Path)>,
    diagnostics: &mut Vec<SettingsDiagnostic>,
) -> Option<u64> {
    let value = document.get(key)?;
    match value.as_u64() {
        Some(value) => Some(value),
        None => {
            invalid(
                origin,
                format!("{key} must be a non-negative integer"),
                diagnostics,
            );
            None
        }
    }
}

fn optional_u32(
    document: &Map<String, Value>,
    key: &str,
    origin: Option<(SettingsScope, &Path)>,
    diagnostics: &mut Vec<SettingsDiagnostic>,
) -> Option<u32> {
    optional_u64(document, key, origin, diagnostics).and_then(|value| {
        u32::try_from(value).ok().or_else(|| {
            invalid(
                origin,
                format!("{key} exceeds the supported integer range"),
                diagnostics,
            );
            None
        })
    })
}

fn optional_object<'a>(
    document: &'a Map<String, Value>,
    key: &str,
    origin: Option<(SettingsScope, &Path)>,
    diagnostics: &mut Vec<SettingsDiagnostic>,
) -> Option<&'a Map<String, Value>> {
    let value = document.get(key)?;
    match value.as_object() {
        Some(value) => Some(value),
        None => {
            invalid(origin, format!("{key} must be an object"), diagnostics);
            None
        }
    }
}

fn optional_enum<T>(
    document: &Map<String, Value>,
    key: &str,
    origin: Option<(SettingsScope, &Path)>,
    diagnostics: &mut Vec<SettingsDiagnostic>,
    parse: impl FnOnce(&str) -> Option<T>,
) -> Option<T> {
    let value = document.get(key)?;
    let Some(value) = value.as_str() else {
        invalid(origin, format!("{key} must be a string"), diagnostics);
        return None;
    };
    let parsed = parse(value);
    if parsed.is_none() {
        invalid(
            origin,
            format!("unsupported {key} value {value:?}"),
            diagnostics,
        );
    }
    parsed
}

fn timeout_ms(
    document: &Map<String, Value>,
    key: &str,
    default: u64,
    origin: Option<(SettingsScope, &Path)>,
    diagnostics: &mut Vec<SettingsDiagnostic>,
) -> u64 {
    optional_timeout_ms(document, key, origin, diagnostics).unwrap_or(default)
}

fn optional_timeout_ms(
    document: &Map<String, Value>,
    key: &str,
    origin: Option<(SettingsScope, &Path)>,
    diagnostics: &mut Vec<SettingsDiagnostic>,
) -> Option<u64> {
    let value = document.get(key)?;
    if value
        .as_str()
        .is_some_and(|value| value.eq_ignore_ascii_case("disabled"))
    {
        return Some(0);
    }
    if let Some(value) = value.as_u64() {
        return Some(value);
    }
    if let Some(value) = value.as_f64().and_then(normalize_timeout_number) {
        return Some(value);
    }
    if let Some(value) = value
        .as_str()
        .and_then(|value| value.trim().parse::<f64>().ok())
        .and_then(normalize_timeout_number)
    {
        return Some(value);
    }
    invalid(
        origin,
        format!("{key} must be a non-negative integer or \"disabled\""),
        diagnostics,
    );
    None
}

fn normalize_timeout_number(value: f64) -> Option<u64> {
    (value.is_finite() && value >= 0.0 && value <= u64::MAX as f64).then(|| value.floor() as u64)
}

fn decode<T: DeserializeOwned>(value: &Value) -> Option<T> {
    serde_json::from_value(value.clone()).ok()
}

fn invalid(
    origin: Option<(SettingsScope, &Path)>,
    message: impl Into<String>,
    diagnostics: &mut Vec<SettingsDiagnostic>,
) {
    let Some((scope, path)) = origin else {
        return;
    };
    diagnostics.push(SettingsDiagnostic {
        scope,
        path: path.to_path_buf(),
        kind: SettingsDiagnosticKind::InvalidValue,
        message: message.into(),
    });
}
