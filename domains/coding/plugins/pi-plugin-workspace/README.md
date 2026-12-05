# pi-plugin-workspace

Programmable workspace plugin (`pi.workspace`) for grounding an otherwise diskless `pi::Agent`
(or `pi-coding` CLI session) in one or more local repository directories.

## Capabilities

- **Agent-scoped or Session-scoped SDK mounting**: attach via `AgentBuilder::plugin(...)` or
  `SessionBuilder::plugin(...)` without introducing any `cwd` or `workspace` fields on `crates/pi`.
- **Tiered workspace-bound toolsets**:
  - `ContextOnly`: prompt injection only (no tools registered).
  - `ReadOnly`: registers workspace-bound `read`, `grep`, `find`, and `ls`.
  - `ReadWrite`: registers `read`, `write`, `edit`, `grep`, `find`, and `ls` (plus optional `.with_bash(true)` when unconfined).
- **Symlink-safe root confinement (`confine_to_roots`)**: resolves existing paths and non-existent
  target ancestors canonically, blocking `../` traversal and symlink escapes both in bound tools and
  via the `tool_call` hook.
- **Repository context discovery**: optional `AGENTS.override.md` / `AGENTS.md` / `CLAUDE.md`
  discovery and `<project_instructions>` injection.
- **Dual-scope `workspace.json` schemas**:
  - Project `<cwd>/.pi/workspace.json` (gated on project trust in `pi-coding`): `roots` and `confineToRoots`.
  - Global `<agent_dir>/workspace.json`: named presets (`workspaces.<name>.{cwd, roots, confineToRoots}` and `defaultWorkspace`), selectable via `pi --workspace <name>`.
