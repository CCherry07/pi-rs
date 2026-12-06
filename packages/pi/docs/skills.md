# Skills, resources, and project trust

Global resources load from the agent directory. Project resources are discovered from the current
project and its ancestors using Pi-compatible precedence.

```text
~/.pi/agent/
├── auth.json
├── memory.json
├── models.json
├── settings.json
├── trust.json
├── SYSTEM.md
├── APPEND_SYSTEM.md
├── skills/
├── extensions/
├── plugins.json
├── plugins.lock
└── plugins/

<project>/.pi/
├── settings.json
├── skills/
├── extensions/
├── plugins.json
├── plugins.lock
└── plugins/
```

Project `.pi` resources are loaded only after the shared trust service approves the project.
Interactive runs prompt when needed; `--print` and `--json` default to untrusted unless a stored
decision or CLI flag decides otherwise. Use `--approve` / `-a` or `--no-approve` / `-na` for a
run-local override.

`AGENTS.override.md`, `AGENTS.md`, and `CLAUDE.md` context discovery is independent of
project trust. Enabling memory also permits the optional `HERMES.md` context source and discovers
trusted repository `.hermes/skills`. Trusted repositories may also provide `.agents/skills` from
`cwd` up to the Git root; user skills under `~/.agents/skills` are always supported.

Skills use a `SKILL.md` file with YAML `name` and `description`. Names follow the Agent Skills
specification (`1..=64` lowercase ASCII letters, digits, and single hyphens); non-conforming names
and descriptions longer than 1024 characters emit warnings under `[Skill warnings]` while still
loading. Missing descriptions or malformed YAML in `SKILL.md` emit warnings and skip loading.
`.gitignore`, `.ignore`, and `.fdignore` files inside skill roots are respected during discovery.

Name collisions keep the first discovered skill and report both the active (`✓`) and skipped (`✗`)
files under `[Skill warnings]`. Resolution precedence (highest to lowest) matches Pi:

1. Explicit `-e` CLI package skills
2. Workspace and project `settings.json` `skills` entries (supporting `+`/`-`/`!` override patterns)
3. Trusted project auto-discovered roots (`.pi/skills`, Hermes `.hermes/skills` when memory is enabled, ancestor `.agents/skills`)
4. User `settings.json` `skills` entries (supporting `+`/`-`/`!` override patterns)
5. User auto-discovered roots (`<agentDir>/skills`, Hermes global skills when memory is enabled, `~/.agents/skills`)
6. Configured package skills
7. Direct CLI `--skill <path>` fallback paths (missing or non-Markdown paths emit warnings)
8. Extension `resources_discover` skill paths

> **Migration note:** Enabled resources (including `~/.agents/skills`) take precedence over direct
> `--skill <path>` arguments on name collisions; users who previously relied on `--skill` to shadow
> a same-named default skill should pass `--no-skills` (`-ns`) or exclude the default skill via
> `settings.json` (`-skills/<name>`).

Pass `--no-skills` / `-ns` to suppress automatic discovery, `settings.skills`, configured packages,
and Hermes managed skill roots while retaining explicit `--skill`, `-e` package, and extension
`resources_discover` skills.

The system prompt advertises the catalog; read the referenced file before using a skill.
`/skill:<name>` expands it explicitly (arguments are appended after the skill block). Resolve
relative references from the skill directory. The `enableSkillCommands` setting controls whether
`/skill:<name>` appears in interactive TUI autocomplete; manually entered `/skill:<name>` commands
and RPC `get_commands` remain available.
