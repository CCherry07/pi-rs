use serde_json::{Map, Value, json};

/// File name written under `<agent_dir>/schemas/` for `settings.json`.
pub const SETTINGS_SCHEMA_FILE_NAME: &str = "settings.schema.json";

/// Returns the JSON Schema (Draft 2020-12) for `<agent_dir>/settings.json`,
/// `<cwd>/.pi/settings.json`, and inline `settings` in `workspaces.json`.
pub fn settings_json_schema() -> Value {
    let mut properties = Map::new();
    properties.insert(
        "$schema".into(),
        json!({
            "type": "string",
            "description": "JSON Schema reference (for example \"./schemas/settings.schema.json\")."
        }),
    );
    insert_model_and_feature_properties(&mut properties);
    insert_runtime_and_resource_properties(&mut properties);
    insert_ui_and_network_properties(&mut properties);

    json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "$id": SETTINGS_SCHEMA_FILE_NAME,
        "title": "Pi Settings",
        "description": "Configuration schema for Pi settings.json and workspace preset inline settings.",
        "type": "object",
        "additionalProperties": true,
        "$defs": schema_defs(),
        "properties": properties
    })
}

fn schema_defs() -> Value {
    json!({
        "ThinkingLevel": {
            "type": "string",
            "enum": ["off", "minimal", "low", "medium", "high", "xhigh", "max"]
        },
        "QueueMode": {
            "type": "string",
            "enum": ["one-at-a-time", "all"]
        },
        "TimeoutMsOrDisabled": {
            "oneOf": [
                { "type": "number", "minimum": 0 },
                { "type": "string", "const": "disabled" }
            ]
        },
        "CompactionModelOverride": {
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "reserveTokens": { "type": "integer", "minimum": 0 },
                "keepRecentTokens": { "type": "integer", "minimum": 0 }
            }
        },
        "PackageSource": {
            "oneOf": [
                {
                    "type": "string",
                    "minLength": 1,
                    "description": "Load all resources from an npm, git, or local package."
                },
                {
                    "type": "object",
                    "required": ["source"],
                    "additionalProperties": true,
                    "properties": {
                        "source": { "type": "string", "minLength": 1 },
                        "autoload": {
                            "type": "boolean",
                            "description": "When false, start empty and only apply explicit resource patterns."
                        },
                        "extensions": { "type": "array", "items": { "type": "string" } },
                        "skills": { "type": "array", "items": { "type": "string" } },
                        "prompts": { "type": "array", "items": { "type": "string" } },
                        "themes": { "type": "array", "items": { "type": "string" } }
                    }
                }
            ]
        }
    })
}

fn insert_model_and_feature_properties(properties: &mut Map<String, Value>) {
    let entries = json!({
        "defaultProvider": {
            "type": "string",
            "description": "Default LLM provider ID."
        },
        "defaultModel": {
            "type": "string",
            "description": "Default model ID."
        },
        "defaultThinkingLevel": {
            "$ref": "#/$defs/ThinkingLevel",
            "description": "Default reasoning/thinking level."
        },
        "modelThinkingLevels": {
            "type": "object",
            "description": "Per-model thinking level overrides keyed by \"provider/modelId\".",
            "additionalProperties": { "$ref": "#/$defs/ThinkingLevel" }
        },
        "thinkingBudgets": {
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "minimal": { "type": "integer", "minimum": 0 },
                "low": { "type": "integer", "minimum": 0 },
                "medium": { "type": "integer", "minimum": 0 },
                "high": { "type": "integer", "minimum": 0 }
            }
        },
        "enabledModels": {
            "type": "array",
            "description": "Optional model allowlist/patterns exposed in /model.",
            "items": { "type": "string" }
        },
        "defaultTools": {
            "type": "array",
            "description": "Explicit base built-in tool names active at session start.",
            "items": { "type": "string" }
        },
        "features": {
            "type": "object",
            "description": "First-party optional runtime capabilities.",
            "additionalProperties": true,
            "properties": {
                "hashline": { "type": "boolean", "default": false },
                "memory": { "type": "boolean", "default": false },
                "subagents": { "type": "boolean", "default": false },
                "schedule": { "type": "boolean", "default": false },
                "skills": { "type": "boolean", "default": true },
                "promptTemplates": { "type": "boolean", "default": true },
                "sessionTransfer": { "type": "boolean", "default": true },
                "tidy": { "type": "boolean", "default": false }
            }
        },
        "tidy": {
            "type": "object",
            "description": "Settings for the built-in tidy presentation plugin (rounded transparent frames, tool-group folding, bash highlighting, and clean copy).",
            "additionalProperties": false,
            "properties": {
                "style": {
                    "type": "string",
                    "enum": ["rounded", "rail"],
                    "default": "rounded"
                },
                "icons": { "type": "boolean", "default": true },
                "groupTools": { "type": "boolean", "default": true },
                "alwaysShowTools": {
                    "type": "array",
                    "items": { "type": "string" },
                    "default": ["edit", "hashline_edit", "spawn_agent"]
                },
                "highlightBash": { "type": "boolean", "default": true },
                "bashResultLines": { "type": "integer", "minimum": 1, "maximum": 50, "default": 3 },
                "writePreviewLines": { "type": "integer", "minimum": 1, "maximum": 50, "default": 6 },
                "renderMarkdownRead": { "type": "boolean", "default": true },
                "showDuration": { "type": "boolean", "default": true },
                "frameMessages": { "type": "boolean", "default": true },
                "cleanCopy": { "type": "boolean", "default": true }
            }
        },
        "codemode": {
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "mode": {
                    "type": "string",
                    "enum": ["on", "only"],
                    "default": "on"
                },
                "inlineBudget": {
                    "type": "integer",
                    "minimum": 0,
                    "default": 3000
                }
            }
        }
    });
    if let Value::Object(map) = entries {
        properties.extend(map);
    }
}

fn insert_runtime_and_resource_properties(properties: &mut Map<String, Value>) {
    let entries = json!({
        "transport": {
            "type": "string",
            "enum": ["auto", "sse", "websocket", "websocket-cached"],
            "default": "auto"
        },
        "steeringMode": {
            "$ref": "#/$defs/QueueMode",
            "default": "one-at-a-time"
        },
        "followUpMode": {
            "$ref": "#/$defs/QueueMode",
            "default": "one-at-a-time"
        },
        "compaction": {
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "enabled": { "type": "boolean", "default": true },
                "reserveTokens": { "type": "integer", "minimum": 0, "default": 16384 },
                "keepRecentTokens": { "type": "integer", "minimum": 0, "default": 20000 },
                "modelOverrides": {
                    "type": "object",
                    "additionalProperties": { "$ref": "#/$defs/CompactionModelOverride" }
                }
            }
        },
        "branchSummary": {
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "reserveTokens": { "type": "integer", "minimum": 0, "default": 16384 },
                "skipPrompt": { "type": "boolean", "default": false }
            }
        },
        "retry": {
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "enabled": { "type": "boolean", "default": true },
                "maxRetries": { "type": "integer", "minimum": 0, "default": 3 },
                "baseDelayMs": { "type": "integer", "minimum": 0, "default": 2000 },
                "provider": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "timeoutMs": { "type": "integer", "minimum": 0 },
                        "maxRetries": { "type": "integer", "minimum": 0 },
                        "maxRetryDelayMs": { "type": "integer", "minimum": 0, "default": 60000 }
                    }
                }
            }
        },
        "defaultProjectTrust": {
            "type": "string",
            "enum": ["ask", "always", "never"],
            "default": "ask",
            "description": "Default trust policy for unknown projects (honored in global and workspace-preset settings only)."
        },
        "shellPath": { "type": "string" },
        "shellCommandPrefix": { "type": "string" },
        "npmCommand": { "type": "array", "items": { "type": "string" } },
        "packages": { "type": "array", "items": { "$ref": "#/$defs/PackageSource" } },
        "extensions": { "type": "array", "items": { "type": "string" } },
        "skills": { "type": "array", "items": { "type": "string" } },
        "prompts": { "type": "array", "items": { "type": "string" } },
        "themes": { "type": "array", "items": { "type": "string" } },
        "enableSkillCommands": { "type": "boolean", "default": true }
    });
    if let Value::Object(map) = entries {
        properties.extend(map);
    }
}

fn insert_ui_and_network_properties(properties: &mut Map<String, Value>) {
    let entries = json!({
        "theme": { "type": "string" },
        "hideThinkingBlock": { "type": "boolean", "default": false },
        "externalEditor": { "type": "string" },
        "outputPad": { "type": "integer", "minimum": 0, "maximum": 1, "default": 1 },
        "presentationDensity": {
            "type": "string",
            "enum": ["comfortable", "compact"],
            "default": "comfortable"
        },
        "presentationIconSet": {
            "type": "string",
            "enum": ["unicode", "ascii"],
            "default": "unicode"
        },
        "editorPaddingX": { "type": "integer", "minimum": 0, "maximum": 3, "default": 0 },
        "autocompleteMaxVisible": { "type": "integer", "minimum": 3, "maximum": 20, "default": 5 },
        "quietStartup": {
            "oneOf": [
                { "type": "boolean" },
                { "type": "string", "const": "header" }
            ],
            "default": false
        },
        "showHardwareCursor": { "type": "boolean" },
        "tuiMode": {
            "type": "string",
            "enum": ["fullscreen", "regular"],
            "default": "fullscreen"
        },
        "fullscreenExitOutput": {
            "type": "string",
            "enum": ["transcript", "resume-hint"],
            "default": "transcript"
        },
        "fullscreenScrollbar": {
            "type": "string",
            "enum": ["auto", "always", "hidden"],
            "default": "auto"
        },
        "fullscreenCopyOnSelect": { "type": "boolean", "default": true },
        "treeFilterMode": {
            "type": "string",
            "enum": ["default", "no-tools", "user-only", "labeled-only", "all"],
            "default": "default"
        },
        "doubleEscapeAction": {
            "type": "string",
            "enum": ["tree", "fork", "none"],
            "default": "tree"
        },
        "markdown": {
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "codeBlockIndent": { "type": "string", "default": "  " },
                "mermaid": {
                    "type": "string",
                    "enum": ["off", "final", "streaming"],
                    "default": "streaming"
                }
            }
        },
        "terminal": {
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "showImages": { "type": "boolean", "default": true },
                "imageWidthCells": { "type": "integer", "minimum": 1, "default": 60 }
            }
        },
        "images": {
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "autoResize": { "type": "boolean", "default": true },
                "blockImages": { "type": "boolean", "default": false }
            }
        },
        "sessionDir": {
            "type": "string",
            "description": "Custom directory storing session JSONL files (honored in global and workspace-preset settings only)."
        },
        "httpProxy": {
            "type": "string",
            "description": "HTTP/HTTPS proxy URL (honored in global and workspace-preset settings only)."
        },
        "httpIdleTimeoutMs": {
            "$ref": "#/$defs/TimeoutMsOrDisabled",
            "default": 300000
        },
        "websocketConnectTimeoutMs": {
            "$ref": "#/$defs/TimeoutMsOrDisabled"
        }
    });
    if let Value::Object(map) = entries {
        properties.extend(map);
    }
}
