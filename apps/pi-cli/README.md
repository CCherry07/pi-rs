# pi CLI

`pi` is the terminal coding-agent product built by `pi-rs`. It can inspect a repository, edit files,
run commands, search code, manage long-running sessions, and work with multiple model providers from
one interactive terminal interface.

The CLI is a Rust implementation of current Pi behavior rather than only an agent-loop library. Its
fullscreen TUI, one-shot output, Pi-compatible NDJSON and stdin/stdout RPC, tools, sessions, model
catalog, skills, and plugins all use the same production runtime.

## Product highlights

- **Interactive coding workspace** — fullscreen Ratatui UI with streamed Markdown, syntax-highlighted
  code, CJK/IME input, command completion, history, scrolling, whole-screen mouse selection, and
  clipboard copy.
- **Repository-aware agent** — built-in `read`, `write`, `edit`, `hashline_edit`, `bash`, `grep`,
  `find`, `ls`, `memory`, and `session_search` tools for understanding projects and carrying durable
  user-approved context between sessions.
- **Multiple providers and models** — built-in OpenAI-compatible, OpenAI Codex, Anthropic, Google
  Gemini and Vertex, xAI, Mistral, Azure OpenAI, Amazon Bedrock, OpenRouter, and GitHub Copilot
  integrations, plus custom providers and models declared in `models.json`.
- **Authentication in the product** — `/login` and `/logout` manage Pi-compatible credentials from
  the TUI; browser/device OAuth and hidden API-key prompts are supported.
- **Persistent Pi v4 sessions** — resume previous work, import Pi coding-agent v1/v2/v3 files,
  queue steering or follow-up messages, branch from earlier messages, navigate the session tree,
  and compact long contexts.
- **Plugin-first customization** — Rust native plugins, Pi-compatible JavaScript/TypeScript
  extensions, skills, commands, provider hooks, and session lifecycle hooks.
- **Project safety** — nearest-ancestor project-trust decisions gate project `.pi` resources,
  extensions, skills, and native plugins before they load.
- **Automation-friendly frontends** — use the same agent through the interactive TUI, final-text
  `--print` output, Pi-compatible NDJSON `--json` events, bidirectional `--mode rpc`, or ACP stable
  v1 with `--acp`.

## Install and start

### npm package

The npm package is the recommended installation when JavaScript/TypeScript extension support is
needed. It requires Node.js 22.19 or newer and installs both `pi` and `pi-rs` commands.

```bash
npm install --global @pi-rs/cli
pi --version
pi
```

The package selects a native optional dependency for the current OS, CPU, and Linux libc. Supported
release targets are macOS arm64/x64, Linux glibc 2.36+ arm64/x64, and Windows MSVC arm64/x64. If npm
skips that optional dependency, the launcher prints exact npx and global-install repair commands
for the installed CLI version and platform, including the public registry override needed when a
mirror is stale.

### Run from source

The repository pins Rust 1.98.0 through `rust-toolchain.toml`.

```bash
git clone https://github.com/pi-rs-community/pi-rs.git
cd pi-rs
npm install --prefix packages/pi
./scripts/pi-dev
```

`scripts/pi-dev` incrementally builds the current host NAPI library and explicitly selects it for
the Node launcher. Both adapters embed a restricted QuickJS runtime for `codemode` tool scripts.
General JavaScript/TypeScript extensions still require the Node launcher; when their
configuration is active the standalone adapter exits with an actionable launcher error instead of silently
omitting extensions. Use `cargo run -p pi-cli -- --no-extensions` for an intentional native-only
run.

## First use

Start the TUI in a project, configure a provider, and select an available model:

```bash
pi --cwd /path/to/project
```

Then run these commands inside the TUI:

```text
/login
/model
```

`/login` opens an inline provider selector and runs API-key or OAuth (browser callback, device code,
or manual code entry) authentication directly inside the TUI editor region without suspending the
fullscreen interface. API keys are masked as you type, OAuth URLs render as clickable links, and
device codes can be copied and opened with `Enter`. The session generation is rebuilt automatically
when login completes so `/model` immediately reflects the new credentials.

Authentication can also be managed before entering the TUI:

```bash
# Select a provider and authentication method interactively
pi auth login

# Start a browser/device OAuth flow directly
pi auth login anthropic --oauth
pi auth login openai-codex --oauth
pi auth login github-copilot --oauth
pi auth login openrouter --oauth
pi auth login xai --oauth

# Configure a cloud credential chain
pi auth login amazon-bedrock
pi auth login google-vertex

# Prompt for an API key without echo
pi auth login anthropic --api-key
pi auth login google --api-key

# Inspect credential metadata without printing secrets
pi auth status

# Check the configured default, or one provider, without a model request
pi auth check --json
pi auth check --provider anthropic --json --no-refresh

# Remove only the stored credential for a provider
pi auth logout anthropic
```

Credentials are stored in Pi-compatible `<agent-dir>/auth.json` with file locking, atomic
replacement, and mode `0600` on Unix. `/logout` removes stored credentials only; environment
variables and credentials declared in `models.json` remain unchanged.

`auth check` returns `ready`/`not_ready`/`invalid` with exit code `0`/`1`/`2`.
It checks the configured default target when no selector is given and prints credentials only
with `--credentials`. OAuth may refresh unless `--no-refresh` is set; API keys are not tested
against the provider. The query does not create a session or load project extensions.

Environment variables are supported as an alternative, including `OPENAI_API_KEY`,
`ANTHROPIC_API_KEY`, `GEMINI_API_KEY`, `GOOGLE_CLOUD_API_KEY`, `XAI_API_KEY`, `MISTRAL_API_KEY`,
`AZURE_OPENAI_API_KEY`, `OPENROUTER_API_KEY`, and `COPILOT_GITHUB_TOKEN`. Vertex also supports ADC
and a service-account file; Bedrock supports its AWS profile/static credential chain and
`AWS_BEARER_TOKEN_BEDROCK`. Explicit CLI credentials take precedence over stored credentials.

## MCP management

Manage local MCP configuration without creating a model session:

```bash
# Add or replace a global stdio server
pi mcp add filesystem -- npx -y @modelcontextprotocol/server-filesystem .

# Add a project-local Streamable HTTP server
pi mcp add --local docs --url https://example.com/mcp --exposure deferred

# Probe configured servers; JSON is suitable for scripts
pi mcp list
pi mcp list --json

# Remove from the same scope that defines it
pi mcp remove filesystem
pi mcp remove --local docs
```

Global configuration is `<agent-dir>/mcp.json`; `--local` writes `<cwd>/.pi/mcp.json`. An explicit
local add/remove is allowed before trust, matching Pi authoring behavior, but the project file remains
ignored by `list` and sessions until the existing project-trust decision permits it. Writes preserve
unrelated JSON and wildcard ordering, validate new definitions, use a per-scope lock and atomic
replacement, and reject stale revisions. Add/remove preserve unrelated invalid definitions so
configuration can be repaired. `list` returns exit code `1` for configuration or enabled-server
connection failures and `0` when every enabled server connects; disabled entries are not failures.
Malformed entries do not hide valid rows. JSON includes `servers`, `errors` and, when applicable,
an untrusted-project `note`; server reports include tool exposure overrides, source provenance and
optional `authProvider`. Unknown login/logout names suggest nearby configured names without exposing
credentials or reading untrusted definitions. HTTP add supports `--oauth-client-id`,
`--oauth-client-secret`, `--oauth-callback-port`, `--oauth-client-name` and
`--oauth-client-registration auto|cimd|dcr`; these author unresolved values without signing in.

Inside a session, bare `/mcp` opens state-dependent server/action selectors. The read-only Tools view
includes hidden tools, original remote names, first-line descriptions and differing effective exposure;
selection and cancellation do not change policy. Global servers can be enabled/disabled only in the
trusted current project, leaving global configuration and credentials unchanged. Back returns to the
parent selector. `/mcp login`, `/mcp logout` and `/mcp reconnect` can omit the name: they pick the sole
eligible/preferred server or open a selector; ambiguous noninteractive requests require a name.
The native composer completes these actions and eligible names from plugin-owned generation metadata.
`/mcp reconnect <name>` invalidates the current attempt and stages a fresh connection for a whole
replacement generation. Ordinary Reload reuses unchanged connections and their last tool/instruction
snapshot; reconnect or changed connection inputs obtain fresh initialize-only instructions. All
eligible servers start concurrently, with one shared 10-second wait only for effective direct exposure.
Indirect-only startup does not wait. Tools-list notifications refresh over the same transport, but
changes publish only at next idle, never during an active turn. `enable`, `disable`, `exposure`, and
`reload` also use the replacement transaction. A true global preparation/registry failure keeps the
current generation, while saved configuration remains on disk for retry or correction. This manager supports server-wide exposure; edit `toolExposure` in the file for
per-tool changes. OAuth `pi mcp login <server> [--timeout <seconds>]` and TUI `/mcp login <server>`
open a browser and listen on an ephemeral loopback port (or the configured callback URL/port).
If launching or listening fails, open the displayed URL and paste the complete redirected address;
shell input is hidden. Without a TTY, browser callbacks and already-authorized probes still work;
only pasted input is disabled. Cancellation/timeout closes the listener and restores shell input.
The whole login defaults to 300 seconds; the shell flag accepts positive finite fractional seconds
within the representable duration range. A successful login performs
a real code exchange and reconnect; semantic login/logout then replace the complete generation.
Embeddings without a native OAuth host retain a manual semantic redirect flow. `logout` deletes only
that server's name/URL credentials. `--local` requires a trusted project-defined transport.
Provider/header authentication is not managed by MCP login/logout: global `auth.provider` uses Coding's
shared stored-first provider credential resolver (`pi auth login`), and explicit Authorization headers
take precedence. Pending, `needs-auth` and per-server failures remain visible without discarding
healthy siblings. Global document/registry invariants still reject preparation. External credential
changes are picked up before the next idle provider submission, transactionally, without freshness-only
session records. Saved loaded-tool choices survive pending discovery as non-executable intent; exact
visible/granted inventory restores them at idle, and explicit deselection clears them. Ambiguous names
are not guessed. A failed tools-list refresh retains the last valid tools with a bounded diagnostic.
Request-lifetime recovery, extension registration and official conformance remain open parity work. The pinned legacy manager likewise has no
per-tool editing UI or interactive live log viewer.

## Tool selection

New sessions start with `read`, `bash`, `edit`, and `write`, in that order. Optional `grep`,
`find`, `ls`, `powershell`, `codemode`, and `tool_search` tools are registered in the ordinary
built-in family for explicit selection. PowerShell execution requires Windows.

- `defaultTools` in `settings.json` replaces only that ordinary built-in base selection (`[]`
  selects no base tools).
- Enabling the `hashline`, `memory`, `subagents`, or `schedule` feature independently appends that
  capability's default tools in order, without duplicates. Naming a feature tool in `defaultTools`
  neither activates a disabled feature nor reorders or excludes an enabled feature's tools.
- On `/reload`, newly enabled feature tools and ordinary tools newly added to `defaultTools` become
  active, disabled feature tools are removed, and existing in-session tool adjustments stay intact.
- CLI flags take precedence for the run: `--tools <list>` selects exact active tools from the
  registered tools (overriding both `defaultTools` and automatic feature/plugin additions without
  registering disabled features), and `--no-tools` disables all tools. MCP configuration may still
  enable its `codemode` or `tool_search` entry point when CLI tool overrides are not set.

```json
{
  "defaultTools": ["read", "bash", "edit", "write", "codemode"],
  "codemode": { "mode": "on", "inlineBudget": 3000 },
  "features": { "hashline": false, "memory": false, "subagents": false, "schedule": false }
}
```

`codemode.mode` accepts `on` (direct tools remain declared) or `only` (their declarations move
inside codemode). `inlineBudget` bounds the estimated tokens used for nested tool declarations.
`features.hashline` adds `hashline_edit` and enables `hashline: true` on read/grep.

## Product modes

| Mode            | Command                         | Best for                                                    |
| --------------- | ------------------------------- | ----------------------------------------------------------- |
| Interactive TUI | `pi`                            | Daily coding, exploration, edits, and long-running sessions |
| Main-screen TUI | `pi --no-fullscreen`            | Terminal-native selection and main-screen output            |
| Final text      | `pi --print "prompt"`           | Shell scripts and one-shot answers                          |
| NDJSON events   | `pi --json "prompt"`            | Integrations that consume structured product events         |
| Stdio RPC       | `pi --mode rpc`                  | Long-lived bidirectional Pi protocol integrations           |
| ACP stable v1   | `pi --acp --no-extensions`       | Zed and other Agent Client Protocol clients                  |
| Piped input     | `printf 'prompt' \| pi --print` | Unix pipelines and generated prompts                        |
| Background daemon | `pi daemon start` / `pi attach` | Single-owner Always-On daemon, remote channels, and live attach/takeover |

`--json` writes the Pi coding-agent v3 session header followed by delta-only Pi session events.
`--mode rpc` accepts strict LF-delimited JSON commands and emits correlated responses plus the same
event projection. Its Node host supports extension confirmation, selection, input and editor
dialogs, notifications, status, text widgets, titles and editor replacement through
`extension_ui_request` / `extension_ui_response`. Custom terminal components use the TUI frontend.
Prompt receipts report `started`, `queued` or `handled` after input preparation; `agent_settled`
reports final settlement and whether the run was aborted. An `abort` response waits for the
session to become idle. Extension-requested shutdown lets the current command and run finish,
while stdin EOF and process signals start disposal. Extension logs are routed to stderr.
Persistent drafts expose their intended `sessionFile` before lazy first-response persistence.
RPC input uses LF framing, accepts CRLF and preserves Unicode separators inside JSON strings.
Send file contents or images through RPC commands; startup `@file` arguments are rejected.
See [Sikemux integration](SIKEMUX.md) for executable selection and native-history boundaries.

`--no-session` keeps the session in memory, including responses, new-session replacements, reloads
and forks. It skips saved-history lookup for `--session` / `--session-id` and leaves no resume entry;
an explicit `--session-id` can still name the fresh in-memory session.
RPC clients may still explicitly switch to saved history afterward. `--mode rpc --no-session` is
suitable for model discovery.

Add `--acp-permissions` to request client authorization before each ACP tool call. The client may
prompt the user or apply its configured policy. `--acp-permission-timeout` defaults to 300 seconds;
only an explicit allow-once response before the deadline releases execution. Rejection, timeout,
cancellation, unknown options and connection errors block the operation. This is independent of
project trust and is disabled by default. See [ACP tool permissions](../../crates/pi-acp/README.md#tool-permissions)
for scope and lifecycle details.

`--acp` serves the official ACP stable-v1 JSON-RPC protocol over stdin/stdout. It supports new,
prompt, cancel, load, resume, list, and close, streams text/thought/tool updates, exposes model and
thinking selectors, and accepts per-session stdio and Streamable HTTP MCP servers. ACP sessions use the normal Pi v4
store, while client-provided MCP configuration is transient and must be provided again on
load/resume. Local `mcp.json` files are not loaded in ACP mode, even for an empty client server list.
Legacy HTTP+SSE servers are not supported. ACP mode currently requires `--no-extensions` when JavaScript/TypeScript extensions
would otherwise be active; native Rust plugins continue to work.

Use `--session-dir <path>` to select journal storage and session-ID lookup without changing the
global `--agent-dir` used for models, credentials and skills. The explicit directory takes priority
over the global `sessionDir` setting; an exact `--session` path still takes priority in non-ACP modes.
ACP supports `--session-dir` but rejects `--session`, because the client creates or resumes sessions.

Shell shorthand works in interactive and one-shot frontends and does not require provider
credentials; RPC exposes the corresponding `bash` command:

```bash
# Run a command and include its output in agent context
pi --print '!git status --short'

# Run a command without adding its output to agent context
pi --print '!!cargo test -p pi-core'
```

## Interactive workflow

Curator maintains global Hermes skills and skills managed by the memory plugin under the current
trusted Git checkout's `.hermes/skills`. Inspect both with `/curator status`; preview maintenance
with `/curator run --dry-run`. Select one library with `--scope global` or `--scope project`:

```text
/curator run --scope project --dry-run
/curator run --scope project --consolidate
/curator adopt project:my-repo:release
/curator pin project:my-repo:release
/curator list-archived --scope project
/curator rollback --scope project --list
/curator rollback --scope project
```

The standalone `pi curator ...` accepts the same arguments and uses the existing project-trust
policy. Local maintenance needs no model. Bare skill names and rollback default to global;
status/run default to both available scopes. Archive and backup IDs for projects include their
scope so they can be passed directly to `restore` or `rollback --id`. Each library has independent
pause state, archives and backups; consolidation stays inside one scope. Handwritten, pinned or
externally edited skills are protected unless explicitly adopted/unpinned as applicable.

Attach image files at startup using `@file` in interactive, print or JSON mode:

```bash
pi @screenshot.png "Explain this error"
pi --print @before.png @after.png "Compare these screenshots"
pi --json '@screen shot.png'
printf 'Context:\n' | pi --print @screenshot.png "Investigate"
```

PNG, JPEG, GIF, WebP and BMP are detected from file contents. Images normally fit within
2000×2000 and the inline encoded-size limit; BMP is converted to PNG. `images.autoResize: false`
in the effective settings disables resizing. `images.blockImages` retains its provider-input
filtering behavior. Text files retain Pi's `<file>` markup and BOM handling, and piped text is
combined before file references and the prompt. Empty files are skipped; malformed detected
images produce visible omission notices.

In the TUI, `Ctrl+V` reads an image or text from the local system clipboard. Following current Pi,
an image is saved as a temporary PNG and its path is inserted into the composer for the agent to
read. These files remain after exit so saved path references keep working. Terminal drag/drop
and normal paste can also insert file paths. Native clipboard reads depend on the OS/session and
are unavailable over SSH; use terminal text/path paste or startup `@file` there. Audio and video
attachments are not implemented yet.

While the agent is idle, `Enter` submits a new prompt. While it is working, `Enter` sends steering
input into the active turn and `Alt+Enter` queues a follow-up for the next turn. Tool calls, provider
errors, queued input, compaction, and session changes remain visible in the same transcript.

The startup card lists successfully resolved JavaScript/TypeScript packages by their effective
`settings.json` `packages` source (for example `npm:@narumitw/pi-lsp@0.49.5`) instead of guessing a
name from an entry path such as `dist/index.ts`. Explicit files and automatic `.pi/extensions`
entries still use compact path labels. Its Rust plugin row contains only successfully loaded native
plugins configured through global or trusted-project `plugins.json`; built-in Rust plugins and
explicit `--plugin` paths are intentionally omitted. Both rows refresh after `/reload` and session
replacement.

Common commands:

| Command                       | Purpose                                                               |
| ----------------------------- | --------------------------------------------------------------------- |
| `/login [provider]`           | Configure OAuth or API-key authentication                             |
| `/logout`                     | Select and remove a stored provider credential                        |
| `/model [provider/model\|id]` | Inspect or change the active model                                    |
| `/scoped-models`              | Select models included in `Ctrl+P` / `Ctrl+Shift+P` cycling           |
| `/thinking <level>`           | Change reasoning depth for the active model                           |
| `/settings`                   | Open the interactive UI and runtime settings picker                   |
| `/theme [name]`               | Preview and switch themes (`system`, `dark`, `light`, or custom JSON) |
| `/hotkeys`                    | Show the active keyboard shortcut reference                           |
| `/new [path]`                 | Start a new session                                                   |
| `/resume [query\|path]`       | Find and continue a previous session                                  |
| `/export [file]`              | Export the active branch as HTML or `.jsonl`                           |
| `/import <file.jsonl>`        | Import and resume a Pi v1/v2/v3 or pi-rs v4 session                   |
| `/share`                      | Share an HTML snapshot through a secret GitHub Gist                    |
| `/compact [instructions]`     | Compact the current context, optionally with guidance                 |
| `/fork`                       | Branch before a selected previous user message                        |
| `/clone`                      | Clone the session at its current position                             |
| `/tree`                       | Navigate the current session tree                                     |
| `/name [name]`                | Show or set the session name                                          |
| `/session`                    | Show session details, usage, and the latest request’s estimated context breakdown                     |
| `/reload`                     | Atomically rebuild plugins, models, resources, and session extensions |
| `/features [global\|project]` | Select optional capabilities, save, and reload the current session    |
| `/workspace [name\|list\|status]` | Inspect or interactively switch configured workspaces             |
| `/mcp [action]`               | Inspect and transactionally manage configured MCP servers              |
| `/trust`                      | Review or change trust for the current project                        |
| `/copy`                       | Copy the last completed assistant response                            |
| `/clear`                      | Clear the visible transcript without deleting the session             |
| `/help`                       | Show the command list                                                 |
| `/quit`                       | Exit the application                                                  |
| `/skill:<name>`               | Invoke a discovered skill                                             |

Thinking follows Pi's ordered `off`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max` scale.
New product sessions default to `medium`; selectors show only levels supported by the active model,
and an explicitly requested unsupported level clamps upward first, then downward.

Plugin-provided commands are added to the same command palette as built-in commands and skills.
Non-builtin slash commands (prompt templates, skills, and external extensions) display Pi-style
source tags (`[p]`, `[u]`, `[t]`, `[u:npm:...]`, `[p:git:...]`) ahead of their descriptions, while
built-in TUI and built-in Rust plugin commands remain untagged. Skills support repeatable
`--skill <PATH>` and `--no-skills` (`-ns`) CLI options (retaining explicit `--skill`, `-e` package,
and extension-discovered skills when automatic discovery is disabled), `+`/`-`/`!` override patterns
in `settings.json`'s `skills` array, `.gitignore`/`.ignore`/`.fdignore` filtering, and
`enableSkillCommands` to toggle interactive autocomplete visibility without disabling manual
`/skill:<name>` expansion. Prompt templates also support
repeatable `--prompt-template <PATH>` and `--no-prompt-templates` (`-np`) CLI options (retaining
explicit `--prompt-template`, `-e` package, and extension-discovered prompts when automatic
discovery is disabled) as well as `+`/`-`/`!` override patterns in `settings.json`'s `prompts`
array. Submitting a slash command does not show `Working...` while it opens a selector or changes
settings.
If the command starts an agent turn, including skill or prompt-template expansion, runtime events
start the normal working indicator. Ordinary prompts keep immediate submission feedback.

Key bindings:

| Key                           | Action                                                                 |
| ----------------------------- | ---------------------------------------------------------------------- |
| `Enter`                       | Complete a selected command, submit while idle, or steer while running |
| `Alt+Enter`                   | Queue a follow-up message                                              |
| `Alt+Up`                      | Restore queued steering/follow-up messages back into the composer      |
| `Ctrl+J` / `Shift+Enter`      | Insert a newline                                                       |
| `Ctrl+G`                      | Edit the current composer draft in `$VISUAL` or `$EDITOR`              |
| `Ctrl+V`                      | Paste a local clipboard image path or text                             |
| `Ctrl+O`                      | Expand or collapse all tool, summary, and skill cards                  |
| `Ctrl+T`                      | Show or hide assistant thinking blocks                                 |
| `Shift+Tab`                   | Cycle thinking level for the active model                              |
| `Ctrl+P` / `Ctrl+Shift+P`     | Cycle forward or backward through scoped models                        |
| `Ctrl+L`                      | Open the model selector                                                |
| `Up` / `Down`                 | Select a command or browse input history                               |
| `Tab` / `@file`               | Complete slash commands, skills, or fuzzy workspace file paths         |
| `Ctrl+Shift+F`                | Search inside the rendered transcript (`Enter` / `Shift+Enter` step)   |
| `PageUp` / `PageDown`         | Scroll the transcript                                                  |
| `Ctrl+Up` / `Ctrl+Down`       | Jump between user/assistant prompt boundaries in fullscreen mode       |
| `Ctrl+End`                    | Jump back to the latest transcript content                             |
| Mouse left-click              | Toggle cards, open OSC 8 links, or click scrollbar / jump pill         |
| Mouse drag / 2x / 3x click    | Select text (char, word, or line) with reverse-video highlight & copy  |
| `Cmd+C` / `Ctrl+Shift+C`      | Re-copy the selection when the terminal forwards the shortcut          |
| `Esc`                         | Close a focused view or interrupt active work                          |
| `Ctrl+C`                      | Close a view, clear the editor, interrupt work, or quit while idle     |
| `Ctrl+Z`                      | Suspend the TUI (`SIGTSTP`) and restore on foreground resume           |
| `Ctrl+D`                      | Quit while idle with an empty editor                                   |

Built-in tool cards render Pi-style status surfaces (`toolPendingBg`, `toolSuccessBg`, `toolErrorBg`):
`edit` and `hashline_edit` show live previews and word-level inline diffs automatically, while `write`,
`bash`, `read`, `grep`, `find`, `ls`, `[compaction]`, `[branch]`, and `[skill]` cards support global
`Ctrl+O` toggling or per-card mouse click expansion. Assistant and user Markdown supports full theme
tokens, 2D LaTeX math (`$...$` / `$$...$$`), configurable Mermaid box-drawing (`mermaidMode`: `off` /
`final` / `streaming`), OSC 8 hyperlinks, and Kitty/iTerm2 inline images (controlled by `showImages`).
Standard selectors (`/model`, `/resume`, `/tree`, `/settings`, `/scoped-models`, `/trust`, `/login`)
and standard extension dialogs (`select`/`confirm`/`input`/`editor`) mount inline in the editor region
framed by `DynamicBorder` while keeping the transcript above and footer below visible.

Themes default to `system`, which adapts to terminal appearance via DEC 2031 live dark/light reports
and OSC 10/11/4 color probing (falling back cleanly to ANSI 16 when unprobed) and supports custom JSON
themes with live 250ms file hot-reload in `<agent-dir>/themes/*.json`, trusted
`<cwd>/.pi/themes/*.json`, and `settings.json` `themes` (`vars`, token fallbacks, `okhsl(...)`,
`oklch(...)`, `#hex`, and 256-color values). Custom shortcut overrides can be placed in
`<agent-dir>/keybindings.json`.

Fullscreen mode (`tuiMode: "fullscreen"`) is the default, supports live switching to `regular` in
`/settings`, replays the final styled transcript on exit (`fullscreenExitOutput: "transcript"`), and
renders an interactive scrollbar (`fullscreenScrollbar: "auto" | "always" | "hidden"`). Fullscreen
selection is application-owned because mouse capture is needed for transcript scrolling.
It covers the complete final frame, including the transcript, startup header, composer, completion
panel, focused bottom views, project-trust prompt, context panel, and footer. Selection highlighting
uses reverse video (`REVERSED`) to preserve underlying colors, and active selection pauses animation
ticks so copyable text remains stable. Releasing a non-empty drag copies immediately when
`fullscreenCopyOnSelect` is enabled (showing a top-right `Copied!` flash), because terminal emulators
commonly consume their native copy shortcuts instead of forwarding them to a fullscreen TUI.
`Cmd+C` / `Ctrl+Shift+C` remain best-effort re-copy shortcuts for terminals that do forward them.
`--no-fullscreen` does not capture the mouse and leaves visible-text selection to the terminal.
`/copy` remains a separate semantic operation that copies the last completed assistant response
without requiring a visible selection.

Clipboard writes use the local native clipboard first. Over SSH they use tmux forwarding when
available and then OSC 52 so the text reaches the local terminal; WSL additionally falls back to
PowerShell. OSC 52 payloads are bounded before encoding.

## Models and providers

The default agent directory is `~/.pi/agent`. Override it with `PI_AGENT_DIR` or `--agent-dir`.
Register custom providers and models in `<agent-dir>/models.json`:

```jsonc
{
  // Comments are supported.
  "providers": {
    "openai-compatible": {
      "api": "openai-completions",
      "baseUrl": "https://api.openai.com/v1",
      "apiKey": "$OPENAI_API_KEY",
      "models": [
        {
          "id": "gpt-4o-mini",
          "name": "GPT-4o mini",
          "reasoning": false,
          "input": ["text", "image"],
          "contextWindow": 128000,
          "maxTokens": 16384
        }
      ]
    }
  }
}
```

Environment references and shell-command values in model configuration are resolved only when a
request is sent; credentials are not copied into the public model catalog. Custom routes support
`openai-completions`, `openai-responses`, `azure-openai-responses`, `mistral-conversations`,
`anthropic-messages`, `google-generative-ai`, `google-vertex`,
`bedrock-converse-stream`, and `pi-messages`. These routes retain their protocol-specific endpoint, authentication,
thinking, image, tool, and streaming behavior instead of treating every service as generic OpenAI.

Pi-compatible provider/model/upsert/override precedence is preserved. Model overrides support all
catalog fields, including partial cost updates, per-key `samplingParams`, headers, and typed
protocol `compat`. Pricing tiers use the highest matching total-input threshold for the whole
request. Compatibility settings alter request serialization, streaming expectations, caching,
routing, thinking, deferred tools, and session-affinity behavior rather than remaining metadata.
Built-in `radius` and custom `oauth: "radius"` gateways (requiring `baseUrl`) use `pi-messages`,
refresh their account catalog from `/v1/config` into `<agent-dir>/models-store.json`, and support
browser PKCE and device-code OAuth via `pi auth login <provider> --oauth`.
Initial model selection uses this priority:

1. explicit `--model` / `--provider` arguments;
2. the model restored from a session, if still available;
3. the catalog default from `models.json`;
4. the runtime fallback.

After editing `models.json`, run `/reload`. A candidate generation is prepared and validated before
it replaces the active generation, so invalid configuration leaves the current session working.

## Sessions and context

Sessions use the Pi v4 JSONL format. A new session exists in memory immediately, but its file is
created only when conversation history is first persisted. Quitting before sending a prompt, or
using only shell shorthand, does not leave an empty resume entry.

By default, a new CLI session is stored at
`<agent-dir>/sessions/<encoded-cwd>/<timestamp>_<session-id>.jsonl`. `--session <path>`,
`--session-dir <dir>`, and the global `sessionDir` setting still override the default location.
Existing files directly under `sessions/` remain discoverable in `/resume` without migration.

Automation can select a stable project-scoped identity and display name at startup:

```bash
pi --session-id 018f4f7c-example --name "BotMux task" --json @prompt.md
```

`--session-id` reopens that exact ID in the current project or creates it when missing; a new file
uses Pi's timestamped `..._<session-id>.jsonl` name and remains deferred until the first assistant
response. It cannot be combined with `--session`. `--name` also has the `-n` short form. Text
`@file` arguments are resolved from `--cwd`, stripped of an optional UTF-8 BOM, and wrapped in Pi's
`<file name="...">` prompt markup. Top-level entry timestamps are written as ISO 8601 strings;
older pi-rs v4 files containing millisecond numbers remain readable. Message timestamps remain
milliseconds.

The product supports:

- session discovery and `/resume`;
- portable active-branch JSONL export and transactional Pi v1/v2/v3 or pi-rs v4 JSONL import;
- self-contained HTML export and secret-Gist sharing through the authenticated GitHub CLI;
- durable steering and follow-up queues;
- branching with `/fork`, `/clone`, and `/tree`;
- manual and automatic context compaction;
- model and thinking-level restoration;
- interrupted-state reduction and provider-context repair;
- preservation of matching tool calls and tool results across persistence and replay.

`/export`, `/import`, and `/share` are registered by the built-in Rust
`SessionTransferPlugin`, not dispatched by CLI command-name branches. Storage and HTML
serialization policy lives in that plugin; `pi-session` only exposes the session-log and migration
primitives it composes. The TUI only renders the generic semantic confirmation used by the import
command.

`/export` writes HTML by default; a destination ending in `.jsonl` writes a portable v4 session.
`/import` accepts Pi coding-agent v1/v2/v3 and native pi-rs v4 JSONL. Legacy files are converted into
a new v4 destination without modifying the source; tree identity, parent links, custom messages,
compaction context, and unknown agent-message extensions are retained. The complete runtime
generation is prepared before switching, and a failed replacement removes the staged destination.

`/share` requires an authenticated `gh` CLI (`gh auth login`). It exports a temporary HTML snapshot,
creates a non-public Gist, and prints both the viewer and Gist URLs. Set `PI_SHARE_VIEWER_URL` to
override the default `https://pi.dev/session/` viewer. Review the transcript before sharing because
tool output can contain source code, local paths, or credentials.

## Agent collaboration

The built-in collaboration feature exposes six tools:

- `spawn_agent { agent, task, fork_turns?, detached? }` starts one child asynchronously and returns its exact
  agent and turn ids.
- `send_message { target, message }` sends information without starting a turn. Assigned children
  may use `target: "parent"`.
- `followup_task { target, task }` reuses the same child session, starting a new turn when idle or
  joining the current turn's follow-up queue.
- `wait_agent { targets, mode?, timeoutMs? }` waits for `any` (race) or `all` (barrier).
  Timeout returns a running snapshot and does not cancel work.
- `interrupt_agent { target }` cancels only the active turn.
- `list_agents {}` returns a read-only descendant-tree snapshot.

There is no workflow script, static DAG schema, or compatibility `subagent` tool. The main model
owns conditions, loops, fanout, races, and replanning. To run independent work concurrently, emit
multiple `spawn_agent` calls in one assistant response, then wait on their returned exact ids.

An agent id names a reusable child session; a turn id names one prompt inside it. Closing or
reloading the owner interrupts active turns, while durable root-session checkpoints reattach
materialized child sessions as idle across reload and process restart without replaying interrupted
tool calls (never-started `queued` launches resume in FIFO order). The desktop can observe a spawned
child as a nested task, while the TUI continues to render its explicitly held primary session.

The default limits are depth 4, 64 cumulative spawns per root session, and 8 simultaneously active
agents. Set the global nesting limit in
`<agent-dir>/extensions/subagent/config.json`:

```json
{ "maxSubagentDepth": 6 }
```

`PI_SUBAGENT_MAX_DEPTH` overrides that value when it is a non-negative integer. A value of `0`
disables spawning from the primary session. The effective ceiling is inherited, and an agent
profile's `maxSubagentDepth` can only tighten it.

The generation-local catalog overlays the `scout`, `worker`, `reviewer`, `oracle`, and
`delegate` built-ins with Markdown definitions from `<agent-dir>/agents/` and, when project
trust permits, the nearest `.pi/agents/` directory:

```markdown
---
name: project-scout
description: Inspect this project and return exact code evidence
aliases: project-explorer
tools: read, grep, find, ls
model: inherit
thinking: low
systemPromptMode: replace
inheritSkills: false
timeoutMs: 900000
allowNestedSubagents: false
maxSubagentDepth: 2
defaultContext: fresh
---

Inspect the assigned paths and return a concise, evidence-backed result.
```

Supported fields are `name`, `description`, `aliases`, `systemPromptMode`,
`inheritProjectContext`, `allowNestedSubagents`, `maxSubagentDepth`, `tools`,
`excludeTools`, `model`, `thinking`, `inheritSkills`, `skills`, `skillPath`,
`defaultContext`, and `timeoutMs`. Omitted selections inherit from the immediate parent.
`model` and `thinking` are profile-only: `spawn_agent` has no per-launch override for either, so
the calling model cannot choose a child runtime selection. Set them in the relevant profile Markdown
(for example `<agent-dir>/agents/worker.md`); omit either field to inherit the parent's current value.
Explicit tools remain below the parent's active-tool ceiling; `memory` is removed from managed
children. A profile with `allowNestedSubagents: false` never receives `spawn_agent`.

`context` is `fresh` or `fork`. Explicit fork requires a persisted parent branch; an implicit
profile fork preference falls back to fresh before the first parent response. Worker and oracle
default to fork. Each `timeoutMs` bounds one turn. Child usage is attributed to the immediate
parent once per turn, so follow-ups do not recount earlier turns.

For copy-paste real-model verification, follow the
[agent collaboration smoke test](../../docs/subagents-smoke-test.md).
## Memory

The default provider follows the memory/self-improvement flow of
[Hermes Agent](https://github.com/NousResearch/hermes-agent/tree/e629c900a87622ddcc31f67a4b4a756b239fbaf0).
It freezes `MEMORY.md` and `USER.md` from `<agent-dir>/pi-hermes-memory/` into the session prompt.
The `memory` tool supports add/replace/remove or atomic batches, targeting `memory` (2,200
characters by default) or `user` (1,375). Successful writes affect subsequent session snapshots.
If memory is full, the current Agent receives existing entries and can consolidate them and retry.
Consolidation failures share a counter across memory/user targets within one invocation. The first
three failures allow correction and retry; the fourth returns `done: true` and instructs the Agent
to continue its user-facing answer without retrying memory. It does not terminate the Agent loop.
A successful write resets the counter, and each new foreground or background invocation starts fresh.

Memory review is due every 10 user requests; skill review is due every 10 model iterations, with
skill-tool use resetting that counter. After a successful final answer, due work is combined into
one background Agent. It inherits the effective prompt, structured history, model, and current
provider authentication. It can read/search files, maintain memory, and create/update reusable
skills. Shell/general file writes are denied unless explicitly opted in and active in the parent.
The review is private: no extra resume entry, no review transcript in the dialogue, no recursive
review. Its assistant, metered-tool, and private-compaction usage is recorded as one
`background_review` adjustment on the parent session and appears in the TUI, `/session`, and RPC
totals. New user requests cancel it and take priority. There is no direct/isolated transport switch
or CLI subprocess fallback.

After its first provider response, a long review can summarize older context in place while
retaining the current request and complete recent tool-call/result groups. The summary uses the
same provider/authentication, has no tools, and shares the review's input-token/time budget. It
cannot modify the main conversation, write a compaction record, or rotate a session. Missing model
window metadata disables this optimization, not the review. Ordinary managed subagents skip
automatic memory/skill reviews (including opt-in lifecycle flushes), while keeping memory injection
and normal memory/skill tools. Reload and nested delegation preserve that distinction.

New foreground-created skills are user-managed; background review creations are curator-managed.
Only the new versioned provenance is recognized: old skills are not migrated or adopted automatically.
Background modifications require managed ownership, no external edits to any package file,
no pin, and a read of the exact file in this review. Deletion
requires verified consolidation into another skill and archives the original. Skills are stored
under `<agent-dir>/pi-hermes-memory/skills/<slug>/SKILL.md`. Explicit project-scope creations use
the active Git checkout's `.hermes/skills/<slug>/SKILL.md`; `.agents/skills` is also discovered as
a cross-tool repository skill root. Repository skill loading and mutation require Pi project
trust. Reload before using a newly created `/skill:<name>` command.

Curator maintains the global Hermes-managed skill library separately from conversation reviews.
It never prunes bundled/hub, external, project, pinned or user-owned skills. It runs in an idle
user session (default: once per 168 hours, at least 2 hours idle), marks skills stale after 30
inactive days, and recoverably archives them after 90 days. First use only initializes the
scheduler. Model-based consolidation is optional and off by default.

```text
/curator status
/curator run --dry-run                 # no skill-library writes
/curator run                           # local inactivity maintenance
/curator run --consolidate             # bounded private model-assisted consolidation
/curator adopt cargo-validation        # explicitly opt a global skill into management
/curator pin cargo-validation          # protect it; use unpin to remove the pin
/curator pause                         # resume re-enables automatic runs
/curator list-archived
/curator archive cargo-validation      # managed, unpinned, unchanged packages only
/curator restore <archive-id>          # refuses destination collisions
/curator backup
/curator rollback --list
/curator rollback --id <backup-id>
```

The same arguments work as `pi curator ...`. Non-model commands need no credentials or session.
Configure `curator` in `hermes-memory-config.json` (or the `providers.hermes` object in
`memory.json`): `enabled`, `intervalHours`, `minIdleHours`, `staleAfterDays`, `archiveAfterDays`,
`consolidate`, `maxInputTokens` (200,000) and `timeoutSeconds` (120). With `consolidate: true`,
`run` also invokes the model. Explicit commands remain available when scheduling is disabled
or paused. Model runs use `llmModelOverride` when configured, otherwise the session model;
they never inherit the conversation or execute general filesystem/shell tools. Model dry-runs
still incur/account for provider usage, but do not change the skill library.

Packages are archived intact, including scripts and binary assets. Pre-run snapshots and reports
live in hidden `.backups`, `.archive` and `.reports` directories under the global skill root;
they are not automatically deleted. Rollback takes a safeguard snapshot and refuses newer
external edits or pins. Use `/reload` after maintenance to rebuild the immutable skill catalog.

Useful retained Pi commands include `/memory [pending|approve|reject|status]`, `/memory-insights`,
`/memory-preview-context`, `/memory-consolidate`, `/memory-skills`, `/memory-index-sessions`, and
`/memory-sync-markdown`. `/refine [focus]` runs the same memory/skill review immediately; an
optional focus is prioritized in its private request. It bypasses automatic review intervals and
`reviewEnabled`, still allows only one review at a time, and is cancelled by a new foreground
request. `memory_search` and 4-shape `session_search` (Browse, Discovery with lineage dedup and
tool calls/results, Read, Scroll) retain searchable existing data. Global `SOUL.md` (resolved from
`soulPath`, `<agent-dir>/SOUL.md`, or `<global-dir>/SOUL.md`) and optional `STANDING.md` are
sanitized and frozen per session alongside `MEMORY.md` and `USER.md`. Legacy project
memory files remain indexed read-only so an upgrade does not discard them; new memory writes only
target the profile-scoped `MEMORY.md` and `USER.md`. Failure notes and optional standing
instructions remain Rust product extensions, not Hermes Agent's exact CLI. Correction regexes no
longer trigger automatic writes.
Extra pre-compaction/shutdown flushes are opt-in, off by default.

See [architecture](../../docs/architecture.md#memory-systems) for the pinned baseline, verified
mechanisms, and remaining Rust-specific adaptations; this is not a byte-for-byte Hermes port.

`<agent-dir>/memory.json` selects the provider; `settings.json` does not own durable-memory policy:

```json
{
  "version": 1,
  "enabled": true,
  "provider": "hermes",
  "providers": {},
  "recall": {
    "maxRecords": 8,
    "tokenBudget": 1200,
    "timeoutMs": 50
  }
}
```

Hermes settings live in `<agent-dir>/hermes-memory-config.json`; if absent, the
`providers.hermes` object in `memory.json` is used. Relevant defaults:

```json
{
  "memoryCharLimit": 2200,
  "userCharLimit": 1375,
  "nudgeInterval": 10,
  "skillNudgeInterval": 10,
  "reviewEnabled": true,
  "reviewExtraTools": [],
  "reviewMaxInputTokens": 600000,
  "memoryNotifications": "on",
  "flushOnCompact": false,
  "flushOnShutdown": false,
  "writeApproval": false,
  "backgroundDeleteGate": true,
  "compaction": {
    "protectFirst": 2,
    "protectLast": 8,
    "maxIneffectiveAttempts": 2,
    "failOpen": true
  }
}
```

Set either nudge interval to 0 to disable that review trigger; `reviewEnabled: false` disables
automatic review entirely but leaves `/refine` available. `memoryNotifications` is `off`, `on`, or
`verbose`: `on` reports compact successful actions, `verbose` adds bounded previews, and `off`
suppresses successful action notices. Boolean `true`/`false` remains accepted as `on`/`off`.
Notifications require a successful memory/skill tool receipt; assistant text alone is never
reported as a write. A nonpositive `reviewMaxInputTokens` removes the aggregate input budget,
but review still has a 16-iteration and 120-second bound. `llmModelOverride` may name a registered
`provider/model`; `llmThinkingOverride` overrides review reasoning. Different-model review uses a
bounded history digest because it cannot reuse the parent's model cache.

`reviewTransport`, `childExtensionPaths`, `memoryMode`, `memoryPolicyStyle`,
`nudgeToolCalls`, `reviewRecentMessages`, and correction-pattern settings have been removed;
there is no compatibility execution path. Do not enable shell tools through `reviewExtraTools`
unless autonomous shell access is intended. Existing user files remain untouched.

For a deterministic regression run:

```sh
cargo test -p pi-plugin-memory-hermes -p pi-runtime
```

For local experimentation, use a disposable agent directory and set `nudgeInterval` or
`skillNudgeInterval` to 1. Finish a conversation, then inspect `/memory-insights` or
`/memory-skills`; asking a new question should cancel an in-flight review. Do not test mutation
against valuable production memory.

## Skills, resources, and project trust

Global resources load from the agent directory. Project resources are discovered from the current
project and its ancestors using Pi-compatible precedence.

```text
~/.pi/agent/
├── auth.json
├── channels.json
├── memory.json
├── models.json
├── settings.json
├── trust.json
├── workspaces.json
├── schemas/
│   ├── settings.schema.json
│   └── workspaces.schema.json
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
trusted repository `.hermes/skills` (owned by the Hermes memory plugin). Trusted repositories may
also provide `.agents/skills`; skills under `~/.agents/skills` are always supported.

## Runtime feature switches

Run `/features` to choose global defaults or settings for the trusted project. Use `↑` / `↓`
to navigate, `Space` to toggle a capability, and `Enter` to save and reload. `Esc` cancels
without writing settings. `/features global` and `/features project` open that scope directly;
untrusted projects can edit only global defaults. All seven capabilities can be disabled, and
`/features` remains available to turn them back on.

Only changed flags are saved, preserving other settings and inherited defaults. Global changes
still respect project overrides. Saving reloads the current session; other open sessions retain
their current capabilities. If reload fails, the selection stays saved and the current session
remains active; fix the reported configuration error and run `/reload` to retry.

You can also set `features` in `<agent-dir>/settings.json` (normally `~/.pi/agent/settings.json`), the
trusted project's `.pi/settings.json` (ordinary sessions), or a workspace preset's inline `settings`
object in `<agent-dir>/workspaces.json` (active workspace presets skip `<cwd>/.pi/settings.json` and merge `Global < Workspace`):

```json
{
  "features": {
    "hashline": false,
    "memory": true,
    "subagents": true,
    "schedule": false,
    "skills": true,
    "promptTemplates": true,
    "sessionTransfer": true
  }
}
```

`skills`, `promptTemplates`, and `sessionTransfer` default to `true`.
`memory`, `subagents`, `schedule`, and `hashline` default to `false`; enable them explicitly
to use those capabilities. Project fields override global fields individually. Run `/reload`
to apply changes to the current TUI session, or start a new session; other open sessions keep their
current generation. A failed generation rebuild keeps the previous session active. Disabling a
feature removes its built-in plugins, commands, tools and background work while keeping saved
memory, skills and schedule data. Provider-specific memory configuration stays in `memory.json`.
Explicit native/JS plugins and MCP configuration remain independent. These switches are a pi-rs
addition; see [the Coding guide](../../domains/coding/README.md#runtime-features) for SDK ceilings
and validation rules.

## MCP servers

Configure MCP separately from settings in `~/.pi/agent/mcp.json` (or `$PI_AGENT_DIR/mcp.json`)
and trusted `<project>/.pi/mcp.json`:

```json
{
  "version": 1,
  "mcpServers": {
    "remote": {
      "type": "http",
      "url": "https://example.com/mcp",
      "headers": { "Authorization": "Bearer ${MCP_TOKEN}" }
    },
    "local": {
      "type": "stdio",
      "command": "node",
      "args": ["/absolute/path/to/server.js"],
      "env": { "API_KEY": "${LOCAL_API_KEY}" },
      "enabled": false
    }
  }
}
```

Project entries replace global servers by name; use `{ "enabled": false }` to disable a global
server in one project. Project files require the normal `/trust` decision. Missing `type` is
inferred from `command` or `url`. Env/header values support embedded `$VAR` / `${VAR}` references,
`$$` / `$!` escapes, and the Rust `${env:VAR}` spelling. Missing or empty references fail visibly.
Explicit relative `cwd` and omitted `cwd` both use the session's working directory.

Enabled, trusted local configurations may use leading `!command` in env/header/OAuth client-secret
values: treat these files as executable configuration. Env/header helpers run afresh when connecting;
OAuth secrets resolve only for explicit sign-in or a needed refresh, never for a usable stored token.
Helpers have a ten-second limit, separate 1 MiB stdout/stderr caps, process-tree cleanup, and require
nonempty trimmed UTF-8 stdout. Commands and captured output are excluded from errors, transcripts
and output files. Concurrent token refresh is shared without sharing callers' cancellation state,
and a request gets at most one 401-triggered retry. Parsing, saving and metadata queries do not run
helpers; neither do disabled entries, untrusted project entries or ACP servers. URL/command/args/cwd
retain their existing Rust path/environment expansion, but never execute value helpers.

`http` means Streamable HTTP, including both JSON and SSE responses. The old standalone HTTP+SSE
transport is not supported. Static/environment-backed authentication headers are supported;
interactive OAuth is available through the management commands above. HTTP redirects are disabled
to protect credentials. ACP never launches a browser: authentication-required errors direct the client
to external `pi mcp login <server>` and a retry. The CLI ACP host explicitly supplies its durable store;
embedded ACP hosts must opt into credential reuse.

```text
/mcp                  # generation-local servers and discovered tool counts
/mcp paths            # configuration locations
/mcp test remote      # explicitly connect to a saved configuration and list tools
/mcp reload           # atomically rebuild the current session
```

Authorization-required entries retain management access without publishing unavailable tools.
Other enabled servers must connect and finish discovery for a candidate generation to activate.
Connection and discovery each have a 30-second per-server timeout. Invalid configuration or an
unavailable server leaves an existing session unchanged on reload. Fix the file (or disable that
server) before creating a new session. MCP tools are named `mcp__<server>__<tool>`; names must remain
unique after normalization. Configurations and credentials are not stored in session logs. Server `notifications/message`
are appended best-effort to private `<agent-dir>/mcp.log`, rotated above 5 MiB to `mcp.log.1`.
Stdio stderr is drained separately into a bounded, redacted in-memory tail used for initialization
failures and disconnect diagnostics, never printed directly to the terminal. `/mcp status` and the
manager show disconnected transports; their tool catalog stays frozen until reload. The log file
is private server output, not a live viewer or protocol transcript.

## Plugins and extensions

### Pi JavaScript/TypeScript extensions

The npm launcher delegates discovery to the Rust `pi-js-package-manager`, using current Pi
PackageManager precedence:

1. repeated `-e` / `--extension` local, npm, or git sources;
2. trusted project `settings.json` extension entries;
3. trusted project `.pi/extensions` auto-discovery;
4. user `settings.json` extension entries;
5. user `extensions` auto-discovery;
6. extension resources from configured local, npm, or git packages.

Package manifests, package filters, ignore files, canonical-path deduplication, missing-package
installation, and `PI_OFFLINE` behavior follow the same discovery layer. `--no-extensions` keeps
explicit `-e` sources but disables settings, package, and automatic discovery.

The Node host receives only the resolved ordered paths; Jiti import and JavaScript callbacks remain
in Node while discovery and install policy remain in Rust.

Package configuration and managed npm/git installs use the same Rust PackageManager:

```bash
pi install npm:example-extension
pi install --local git:github.com/example/project-extension@v1 --approve
pi list
pi update --extensions
pi update npm:example-extension
pi remove npm:example-extension
```

`install` and `remove` use user scope by default; `--local` selects trusted project scope. Exact npm
versions stay pinned during update, while npm ranges and unversioned packages update in their
managed scope. Git updates reconcile the configured ref or the checkout's upstream branch. Bare
`pi update` retains current Pi's self-update meaning; pi-rs does not yet implement self-update, so
use `--extensions` for all JavaScript packages.

```bash
# Installed npm launcher
pi --cwd /path/to/project
pi --no-extensions -e /path/to/extension.ts

# Development launcher
npm install --prefix packages/pi
./scripts/pi-dev --cwd /path/to/project
```

See [`packages/pi/README.md`](../../packages/pi/README.md) for the supported Pi extension API and
explicit compatibility gaps.

### Native Rust plugins

Author commands scaffold the plugin and provider kinds, build on the current native target, and generate
verified local/remote manifests:

~~~bash
pi plugin new hello --kind plugin
pi --cwd hello plugin package
pi plugin verify hello/dist
pi plugin merge bundles/mac bundles/linux --output release
pi plugin publish github --bundle release --repo OWNER/REPO --tag v0.1.0
~~~

Use --sdk /path/to/pi-rs with new for a local SDK checkout. Builds default to release; --debug
uses the dev profile and --locked requires the completed Cargo.lock. Outputs must not exist.
See [native author tools](../../crates/pi-plugin-manager/docs/authoring.md) for CI, registry metadata and
exact-build SDK compatibility. These commands do not require provider credentials.

Native plugins are version-locked dynamic libraries loaded from global manifests, trusted project
manifests, or explicit `--plugin` paths.

```bash
pi --plugin /path/to/plugin.dylib
pi plugin install /path/to/package
pi plugin install https://example.com/pi-plugin-release.json
pi plugin install registry:frontend-check@^1 \
  --registry https://plugins.example/index.json
pi plugin list
pi plugin sync
pi plugin remove <plugin-id>
```

Pass `-l` to plugin-management commands to operate on the trusted project's `.pi` configuration
instead of the global agent directory. See
[`crates/pi-plugin/docs/native.md`](../../crates/pi-plugin/docs/native.md) for the native author API and
[`crates/pi-plugin-manager/README.md`](../../crates/pi-plugin-manager/README.md) for package and
registry formats.

## Always-On daemon and Feishu channel

`pi daemon` runs a single-owner background coding agent with SQLite-backed durable Inbox/Outbox,
0-token deferred tool approvals, isolated Git worktrees, `GuestOncall` read-only group sandboxing,
and live terminal takeover (`pi attach`).

### Configure Feishu / Lark (`channels.json` or environment variables)

Create `<agent-dir>/channels.json` (default `~/.pi/agent/channels.json`) with strict `0600`
permissions (world- or group-accessible files and symlinks are rejected with exit code `64`):

```json
{
  "feishu": {
    "enabled": true,
    "domain": "feishu",
    "appId": "cli_xxxxxxxxxxxx",
    "appSecretEnv": "FEISHU_APP_SECRET",
    "cardMode": "auto",
    "followUpWithoutMention": false,
    "throttleMs": 300
  }
}
```

```bash
chmod 600 ~/.pi/agent/channels.json
```

### Configure unattended permissions (`settings.json`)

Daemon tool permissions use a Claude Code-style orthogonal two-layer model configured under
`"permissions"` in `~/.pi/agent/settings.json` (and additively merged with trusted
`<repo>/.pi/settings.json` or workspace presets, which can never remove global `deny`/`ask` rules
or escalate `defaultMode`):

```json
{
  "permissions": {
    "defaultMode": "auto",
    "deny": [
      "Read(.env)",
      "Read(~/.ssh/*)",
      "Bash(rm -rf *)"
    ],
    "ask": [
      "Bash(git push *)",
      "mcp__github__*"
    ],
    "allow": [
      "Bash(cargo test *)",
      "Bash(npm run *)",
      "mcp__argos__*"
    ]
  }
}
```

- **Precedence (`deny` > `ask` > `allow`):** Explicit `deny` beats everything (including `bypass`).
  `ask` forces approval (or denies in `plan`/`dont-ask`). `allow` auto-approves safe single commands
  (failing closed on unquoted compound shell operators like `&&`/`;`/`|`/`$(...)`/redirections).
- **Built-in high-risk guardrails:** Destructive deletions (`rm -rf`, `git reset --hard`,
  `git clean -fd`), remote publishes/pushes (`git push`, `npm publish`, `cargo publish`,
  `gh pr merge`), privilege escalation (`sudo`, `launchctl`, `systemctl`), pipe-to-shell
  (`curl ... | sh`), and sensitive credential paths (`.env`, `~/.ssh/*`, `~/.aws/*`,
  `~/.pi/agent/auth.json`, `channels.json`, `daemon/state.db`) always ask (except in direct-Owner
  `bypass`).
- **Modes (`permissions.defaultMode`, or `--permission-mode` / `PI_DAEMON_PERMISSION_MODE`):**
  - `auto` *(default)*: auto-allows routine local dev (edits, routine local shell, subagents) on
    direct Owner turns while guarding high-risk commands, mutating external/MCP tools, and
    `codemode`. Background timer/alert wakes stay conservative (`default` fallback).
  - `default` *(aliases: `manual`, `strict`)*: read-only builtins, read-only MCP tools, safe
    read-only shell commands, and isolated-worktree edits/allowlisted builds only; prompts on other
    mutations.
  - `accept-edits`: auto-allows local file edits outside sensitive paths; prompts on non-readonly
    `bash` and external tools.
  - `plan`: strict read-only inspection (denies all mutations without prompting).
  - `dont-ask`: fail-closed non-interactive mode (denies anything not pre-authorized).
  - `bypass` *(legacy alias: `trust-owner`)*: skips prompts on direct Owner turns while still
    enforcing explicit `deny` rules, clamping background wakes to `auto`, and preserving
    `GuestOncall` isolation.
- **Remembering rules from Feishu / CLI:** Safe deferred calls include a **"📌 记住规则"** button
  (or `pi approve <id> --remember`) that atomically appends the narrow rule (such as
  `Bash(cargo test *)` or `mcp__feishu__create_doc`) to `~/.pi/agent/settings.json`
  `permissions.allow` and hot-enables it immediately across active sessions. High-risk commands
  (`git push`, `rm -rf`, `.env`, arbitrary shell scripts) remain one-time approval only.
- Legacy `"daemon": { "permissionMode": ... }` in `channels.json` continues to work (precedence:
  CLI/env > `channels.json` > `settings.json` `permissions.defaultMode` > `auto`) and hot-reloads
  on `pi daemon reload`.
- Set `"domain": "lark"` for international Lark (`https://open.larksuite.com`) or an `http(s)://`
  custom base URL for internal proxies/testing.
- Inline `"appSecret"` is accepted inside the `0600` file when `"appSecretEnv"` is omitted.
- When `<agent-dir>/channels.json` (or its `"feishu"` section) is absent, `pi daemon` falls back
  to `FEISHU_APP_ID`, `FEISHU_APP_SECRET`, optional `FEISHU_DOMAIN` (`feishu` | `lark` | URL),
  and optional `FEISHU_CARD_MODE` (`auto` | `cardkit` | `patch`).

### Feishu Open Platform self-built app checklist

1. Create an enterprise **Self-Built App** and enable the **Bot** capability.
2. Under **Events & Callbacks**, select **Receive events through persistent connection (WebSocket)**
   (no public IP, domain, or webhook URL required) and subscribe to:
   - Event: `im.message.receive_v1`
   - Callback: `card.action.trigger`
3. Grant the 7 required permissions:
   - `im:message`
   - `im:message:send_as_bot`
   - `im:message.p2p_msg:readonly`
   - `im:message.group_at_msg:readonly`
   - `im:message:readonly`
   - `im:resource` (outbound image/file uploads)
   - `cardkit:card:write` (CardKit v1 streaming typewriter cards; `cardMode: "auto"` falls back
     automatically to `PATCH /im/v1/messages/:id` if not granted)
4. Use one dedicated `App ID` per running `pi daemon` instance so Feishu WebSocket delivery does
   not split events across machines.

### Start, pair, reload, and manage approvals

```bash
# Start the background daemon and inspect active channels
pi daemon start
pi daemon status

# Issue a 6-digit owner pairing code, then send the code to the bot in a Feishu DM
pi daemon pair feishu

# Optionally allowlist an Oncall group (non-owner @Bot messages run in read-only GuestOncall mode)
pi daemon pair feishu --oncall-group oc_xxxxxxxxxxxx --workspace my-service

# Atomically reload channels.json (invalid configs roll back leaving the prior WS connection alive)
pi daemon reload

# Inspect or take over a daemon session from the local terminal, or resolve approvals from CLI
pi attach
pi approve <approval-id>
pi reject <approval-id> [--silent]

# Cleanly stop the daemon
pi daemon stop
```

## Development

CLI startup and frontend selection live in `src/lib.rs`; `pi-coding::ProductSessionFactory` assembles
the production runtime generation for every presentation adapter. Terminal ownership remains in
this crate, while reusable product, agent, provider, plugin, resource, and session behavior stays
in the workspace libraries.

Run the CLI directly during development:

```bash
# Complete Node-hosted product with JavaScript extensions
./scripts/pi-dev

# BotMux-style launch; required when its agent_settled extension is enabled
./scripts/pi-dev --session-id 018f4f7c-example -e /path/to/botmux-turn-boundary.ts @prompt.md

# Intentional native-only modes
cargo run -p pi-cli -- --no-extensions
cargo run -p pi-cli -- --no-extensions --print "summarize this repository"
cargo run -p pi-cli -- --no-extensions --json "list the Rust crates"

# Quality gates
cargo fmt --all -- --check
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
git diff --check
```

## Packaging and release

Build a standalone archive and NAPI binding for the current target:

```bash
cd packages/pi && npm install && cd ../..
./scripts/package-target.sh aarch64-apple-darwin
```

Target builds produce a standalone archive, a platform NAPI binding, and SHA-256 checksums under
`dist/release/`. On macOS or Linux, install a standalone archive with:

```bash
./scripts/install-package.sh

# Or choose an exact archive and destination
INSTALL_DIR=/usr/local/bin ./scripts/install-package.sh \
  dist/release/pi-<version>-<rust-target>.tar.gz
```

The npm release uses a small `@pi-rs/cli` root package plus exact-version native platform packages.
Platform packages publish first and the root package publishes last. Release Please owns the
version/changelog PR; the protected workflow publishes through npm Trusted Publishing OIDC and
validates each accepted publish against the exact staged tarball before publishing the draft GitHub
release; reruns verify exact registry metadata for already-published versions. See
[`packages/pi/README.md`](../../packages/pi/README.md#distribution--发布) for the release workflow.

Release artifacts currently use checksums and native smoke tests but are not
Developer-ID/Authenticode signed or notarized. Never include `.env` files, API keys, or OAuth tokens
in a distribution artifact.
