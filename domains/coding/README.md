# pi-coding

`pi-coding` is the headless product integration layer for embedding Pi in the CLI,
desktop application, and other presentation adapters.

It owns the product runtime composition: providers and model catalogs, built-in
tools, skills, memory, subagents, settings, project trust, plugin generations,
and session construction. This is selection, settings adaptation, cross-plugin wiring,
and transactional generation activation—not ownership of each component's implementation.
Domain configuration and validation stay with the corresponding crates, whose APIs accept
their own typed inputs rather than `pi_coding::Config`. It does not own terminal, Tauri, RPC,
or other presentation behavior; Desktop extension package discovery lives in the Desktop app.
MCP client, local configuration management and `/mcp` commands live together in `pi-plugin-mcp`.
The Coding composition only supplies the resolved trust decision and prepares/registers the candidate plugin;
callers managing MCP files use `pi_plugin_mcp::McpLibrary` directly.

```rust
use pi::CreateSessionOptions;
use pi_coding::{Config, CreateSessionOptionsWorkspaceExt, Pi};
use pi_plugin::PresentationMode;

let config = Config::new(cwd.clone(), agent_dir);
let pi = Pi::builder(config)
    .presentation_mode(PresentationMode::Rpc)
    .build()?;
let session = pi.sessions()
    .create_session(CreateSessionOptions::jsonl(session_path).with_cwd(cwd)?)
    .await?;
```

## Internal responsibilities

- `host`: product entry points (`Pi`, `Config`) backed by `pi::AgentHarness::from_factory`,
  disk-to-SDK injection (`host::disk_bridge` loading `models.json`, `models-store.json`,
  `workspaces.json`, `~/.codex`, `.pi/mcp.json`, and process env), runtime feature ceilings and
  `/features`, project trust policy/persistence (`host::trust`), and pure settings-to-domain option
  adapters (`GenerationSettings`).
- `auth`: locked `auth.json` implementation of `pi::CredentialRepository` (`file_store`),
  JavaScript extension OAuth hooks (`js_oauth`), and Coding settings-aware `check_auth` adapter
  over `pi::providers::catalog`.
- `workspace/` (`pi-workspace`) & `tool-support/` (`pi-tool-support`): Coding domain value types
  (`WorkspaceSpec`, `WorkspaceSnapshot`, `CodingHostContext`), Pi v4 `"cwd"` / `"pi-rs.workspace"`
  codecs, `CodingContextExt`, `SessionHeaderWorkspaceExt`, `CreateSessionOptionsWorkspaceExt`, and
  filesystem path/diff/mutation helpers shared by Coding tools and hosts.
- `plugins/` (subcrates): Coding-specific plugins split into `plugins/core/` (local filesystem/shell
  tools `read`, `write`, `edit`, `grep`, `find`, `ls`, `bash`, `powershell`) and `plugins/features/`
  (`pi-plugin-workspace` supporting `<agent_dir>/workspaces.json` workspace presets,
  `--workspace` / `--add-dir`, interactive `/workspace` switching, symlink-safe `confineToRoots`,
  and tiered SDK toolsets, plus `hashline-edit`, `codemode`, `memory-hermes`, `schedule`, and
  `session-transfer`).
- `prompt`: system-prompt section rendering, project context (`AGENTS.md`/`CLAUDE.md`), and
  append-prompt discovery.
- `generation`: candidate generation orchestration (`ProductSessionFactory`) assembling candidate
  generations via `pi::GenerationBuilder`, staged product activation/rollback, declarative built-in
  tool/feature composition, and runtime inventory labels; built-in LLM catalog registration, MCP
  session supervision, and tool-image normalization live in domain-neutral `pi-provider-catalog`,
  `pi-plugin-mcp-session`, and `pi-plugin-tool-images`.
- `session`: Coding local shell execution (`CodingShellExecutor`) and summary compaction
  policy (`CodingCompactionPolicy`).

Runtime and session registration share one borrowed `GenerationComponents` view of already-prepared
native/JavaScript/MCP/memory/subagent components, while `GenerationSettings` keeps per-generation
resolved settings and diagnostics out of caller-owned `Config`. `GenerationComponents` carries no
credentials, configuration or activation state. Runtime capabilities and overlays remain explicit
inputs; built-in provider preparation owns the shared transport and keeps test credential overrides
out of the runtime seam.

These subsystems are private. `Pi`, `Config`, and `ProductSessionFactory` live in `pi-coding`;
managed-session operations retain their existing behavior. Subsystem unit tests live beside their
owners; factory and integration tests focus on lifecycle, trust and transactional preparation.

## Runtime features

`settings.json` selects first-party features for CLI, Desktop, and other Coding entry points.
The interactive `/features` command chooses a scope and edits these flags. `/features global`
and `/features project` open a scope directly. `Space` toggles the focused capability; `Enter`
saves and reloads the current session; `Esc` cancels. Cancellation
keeps the current settings. Only edited flags are written, preserving other settings and
project inheritance. The command remains registered when every optional feature is disabled.

Global settings live in `<agent-dir>/settings.json` (normally `~/.pi/agent/settings.json`);
trusted `<cwd>/.pi/settings.json` overrides individual fields for ordinary project sessions.
When a workspace preset from `<agent-dir>/workspaces.json` is active (whether or not it defines
an inline `settings` object), `<cwd>/.pi/settings.json` is skipped and only `Global < Workspace`
is merged as a declarative read-only overlay:

```json
{
  "features": {
    "memory": true,
    "subagents": true,
    "schedule": false,
    "skills": true,
    "promptTemplates": true,
    "sessionTransfer": true
  }
}
```

`hashline`, `memory`, `subagents`, and `schedule` default to `false`; `skills`,
`promptTemplates`, and `sessionTransfer` default to `true`. Fields must be booleans; invalid values
produce settings diagnostics and fall back to defaults, without discarding valid sibling fields. New sessions
read current settings. Existing sessions apply changes when reloaded (TUI `/reload` or the
managed session reload API); editing a file does not change live registries or other sessions.
Malformed JSON retains that scope's last valid in-process document. If candidate generation
construction fails, the previous session remains active. Disabling a feature retains its data.

Rust embedders may additionally restrict features through `Config::features`. This host ceiling
defaults to all enabled; settings cannot re-enable a feature explicitly disabled by the host:

```rust
use pi_coding::{Config, Features, Pi};

let mut config = Config::new(cwd, agent_dir);
config.features = Features {
    memory: true,
    skills: true,
    ..Features::none()
};
let pi = Pi::builder(config).build()?;
```

The available flags are `hashline`, `memory`, `subagents`, `schedule`, `skills`,
`prompt_templates`, and `session_transfer` (export/import/share commands).
`Features::all()` is equivalent to `Features::default()`; `Features::none()` disables
these seven features while retaining providers, filesystem/shell tools, core session
management, and independently configured native/JavaScript/MCP plugins.

Disabling a feature omits its built-in registration and corresponding session hooks,
not just its tools. Disabled memory does not load `memory.json` or start memory work;
disabled scheduling does not start its scheduler. Skills remain usable without
subagents or memory. Feature-specific settings still apply when enabled.
The host captures its ceiling and intersects it with the freshly loaded settings for each
new/resumed/forked session and reload. The feature selection is not stored in session history.

By default, settings enable `skills`, `promptTemplates`, and `sessionTransfer`.
`hashline`, `memory`, `subagents`, and `schedule` require explicit enablement through settings.json
or `/features`. The host ceiling permits them without automatically selecting them.
New sessions use `read`, `bash`, `edit`, and `write` as the ordinary base selection; `defaultTools`
replaces that base selection (`[]` means no base tools), while enabled features independently append
their default tools unless bounded by `Config::selected_tools` (`--tools`) or `Config::disable_tools`
(`--no-tools`).

These are **runtime flags, not Cargo features**: dependencies are still compiled.
They select first-party composition, not a security boundary for explicitly loaded
plugins. Existing extension/MCP configuration remains independent. Read-only Desktop
skill-file management also remains available independently of session features.
Disabling `skills` or `prompt_templates` removes the corresponding built-in plugin
entirely, including explicit resource paths; this is a deliberate pi-rs product policy,
not Pi's automatic-discovery-only `noSkills`/`noPromptTemplates` behavior.
AGENTS.md/CLAUDE.md and general system-prompt resources are unaffected.

The crate is currently workspace-internal (`publish = false`). `pi-plugin`
is the separate authoring interface for native plugins.

## Framework integration

Use `pi` (`pi::Agent` / `pi::AgentHarness`) for pure programmable, domain-neutral agent embedding
and this crate (which itself composes `Pi` and `ProductSessionFactory` directly on `pi::AgentHarness`
and `pi::GenerationBuilder`) for the complete Coding product.
Both entry points share `SessionGenerationFactory`, `MultiSessionManager`, the v4 journal and
the unified plugin lifecycle.

`session::CodingShellExecutor` supplies local shell execution and configured defaults;
`session::CodingCompactionPolicy` supplies Coding summary prompts and file-operation tracking.
`generation::composition` chooses the private `prompt::CodingSystemPrompt` adapter; `prompt`
owns Coding prompt assembly and project-context rules within this crate. Generic sessions do not
select these policies implicitly. `settings/` remains the independent `pi-settings` crate shared
with CLI and JS package management; it preserves the existing settings API and file format.
