use serde_json::{Value, json};

/// File name written under `<agent_dir>/schemas/` for `<agent_dir>/workspaces.json`.
pub const WORKSPACES_SCHEMA_FILE_NAME: &str = "workspaces.schema.json";

fn workspace_root_entry_schema() -> Value {
    json!({
        "oneOf": [
            {
                "type": "string",
                "minLength": 1,
                "description": "Additional workspace root path (absolute, ~-prefixed, or relative to cwd)."
            },
            {
                "type": "object",
                "required": ["path"],
                "additionalProperties": false,
                "properties": {
                    "name": {
                        "type": "string",
                        "description": "Display label for this workspace root."
                    },
                    "path": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Filesystem path to this workspace root."
                    }
                }
            }
        ]
    })
}

/// Returns the JSON Schema (Draft 2020-12) for `<agent_dir>/workspaces.json`.
///
/// References `./settings.schema.json` in the sibling `<agent_dir>/schemas/` directory
/// so editors validate and autocomplete inline `settings` per workspace preset.
pub fn workspaces_json_schema() -> Value {
    json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "$id": WORKSPACES_SCHEMA_FILE_NAME,
        "title": "Pi Workspaces",
        "description": "Named multi-root workspaces and per-workspace settings presets in <agent_dir>/workspaces.json.",
        "$defs": {
            "WorkspaceRootEntry": workspace_root_entry_schema(),
            "WorkspacePreset": {
                "type": "object",
                "required": ["name", "cwd"],
                "additionalProperties": false,
                "properties": {
                    "name": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Unique workspace preset name used by --workspace <name> and /workspace <name>."
                    },
                    "cwd": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Primary working directory (absolute, ~-prefixed, or relative to <agent_dir>)."
                    },
                    "roots": {
                        "type": "array",
                        "default": [],
                        "description": "Additional directory roots mounted into this workspace.",
                        "items": { "$ref": "#/$defs/WorkspaceRootEntry" }
                    },
                    "confineToRoots": {
                        "type": "boolean",
                        "default": false,
                        "description": "When true, confines file tool access to cwd and declared roots."
                    },
                    "default": {
                        "type": "boolean",
                        "default": false,
                        "description": "Marks this entry as the target of --workspace default (at most one entry)."
                    },
                    "description": {
                        "type": "string",
                        "description": "Human-readable summary displayed in /workspace."
                    },
                    "settings": {
                        "$ref": "./settings.schema.json",
                        "description": "Workspace-scoped settings merged over global settings.json (project .pi/settings.json is skipped when a workspace preset is active)."
                    }
                }
            }
        },
        "oneOf": [
            {
                "type": "object",
                "required": ["workspaces"],
                "additionalProperties": false,
                "properties": {
                    "$schema": {
                        "type": "string",
                        "description": "JSON Schema reference (for example \"./schemas/workspaces.schema.json\")."
                    },
                    "workspaces": {
                        "type": "array",
                        "items": { "$ref": "#/$defs/WorkspacePreset" }
                    }
                }
            },
            {
                "type": "array",
                "items": { "$ref": "#/$defs/WorkspacePreset" }
            }
        ]
    })
}
