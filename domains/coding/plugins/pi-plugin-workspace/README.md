# pi-plugin-workspace

Programmable workspace plugin (`pi.workspace`) for grounding an otherwise diskless `pi::Agent`
(or `pi-coding` CLI session) in one or more local repository directories.

## Capabilities

- **Agent-scoped or Session-scoped SDK mounting**: attach via `AgentBuilder::plugin(...)` or
  `SessionBuilder::plugin(...)` without introducing any `cwd` or `workspace` fields on core crates
  (`pi-core`, `pi-plugin`, `pi-agent`, `pi-runtime`, `pi-session`, `pi`). Re-exports Coding
  workspace value types and codecs from `pi-workspace` (`domains/coding/workspace`).
- **Tiered workspace-bound toolsets**:
  - `ContextOnly`: prompt injection only (no tools registered).
  - `ReadOnly`: registers workspace-bound `read`, `grep`, `find`, and `ls`.
  - `ReadWrite`: registers `read`, `write`, `edit`, `grep`, `find`, and `ls` (plus optional `.with_bash(true)` when unconfined).
- **Symlink-safe root confinement (`confine_to_roots`)**: resolves existing paths and non-existent
  target ancestors canonically, blocking `../` traversal and symlink escapes both in bound tools and
  via the `tool_call` hook.
- **Repository context discovery**: optional `AGENTS.override.md` / `AGENTS.md` / `CLAUDE.md`
  discovery and `<project_instructions>` injection.
- **Workspace preset configuration (`<agent_dir>/workspaces.json`)**:
  - Global `<agent_dir>/workspaces.json` (default `~/.pi/agent/workspaces.json`): JSON array of named workspace entries (`[{ "name", "primaryRoot", "roots"?, "confineToRoots"?, "default"?, "description"?, "instructions"?, "instructionsFile"?, "settings"? }]`) or `{ "$schema"?: "./schemas/workspaces.schema.json", "workspaces": [...] }`, selectable at startup via `pi --workspace <name>` and switched interactively inside the CLI/TUI via `/workspace` (opens a selector) or `/workspace <name>` / `/workspace switch <name>`. When a workspace preset is active (with or without inline `"settings"`), `<cwd>/.pi/settings.json` is skipped and only `Global < Workspace preset` is merged as a declarative read-only overlay. Sessions default to `<agent_dir>/sessions/--workspace-<name>--/` (or `settings.sessionDir` when configured), and `--session-id` / TUI `/resume` scope to the active preset.
  - Local JSON Schemas (`<agent_dir>/schemas/{settings,workspaces}.schema.json`): idempotently synced by `pi-coding` / `pi-cli` so configuration files can reference local `$schema` paths offline (`workspaces.schema.json` links preset `"settings"` via `"$ref": "./settings.schema.json"`).
