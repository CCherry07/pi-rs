# pi-rs agent guide

## Mission

Build `pi-rs` into a production-quality Rust implementation of the current Pi coding-agent
product. Match observable Pi behavior where it is intentional, while keeping the Rust design
plugin-first, generation-based, and strongly typed. The target is a usable CLI/TUI product, not
only a library port.

Treat `legacy/pi` as the local behavior oracle. Verify the relevant current TypeScript source before
claiming Pi compatibility; do not implement from memory or from an older Pi shape.

## Current baseline

- A generation-based runtime registers unified Agent/Session plugins and independent provider/catalog
  plugins and rebuilds factory-backed plugins on reload.
- Version-locked native Plugin/ProviderPlugin implementations are exported through `pi-plugin`, loaded
  from manifests or explicit paths, and adapted into those same generation factories.
- Skills, `models.json`, project resources, OpenAI-compatible routing, production filesystem/shell
  tools, and deterministic scripted-provider test support are integrated.
- Pi-compatible project trust persists nearest-ancestor decisions, prompts interactively, and
  gates project `.pi` resources and project skill roots before generation construction.
- Pi v4 sessions support resume, queues, branching, compaction, context repair, recovery reduction,
  and lazy first-response persistence through `AgentSessionRuntime`.
- The Ratatui CLI provides interactive, print, and NDJSON modes with fullscreen operation, product
  events, slash-command selectors, Markdown rendering, history, scrolling, selection, and IME input.

## Context pointers

- **Architecture changes:** read [`docs/architecture.md`](docs/architecture.md) before changing
  cross-crate boundaries, plugin lifecycles, runtime generations, prompt assembly, event ordering,
  model selection, or session persistence.
- **Pi conformance:** inspect the corresponding implementation under `legacy/pi` before changing a
  user-visible behavior, wire format, hook contract, command, session rule, or resource precedence.
- **CLI/TUI changes:** read [`apps/pi-cli/README.md`](apps/pi-cli/README.md) and the focused tests in
  `apps/pi-cli/src/tui.rs` before changing terminal modes, input behavior, commands, transcript
  rendering, scrolling, selection, or status presentation.
- **Native plugins:** read [`crates/pi-plugin/docs/native.md`](crates/pi-plugin/docs/native.md) before
  changing export macros, descriptors, manifests, compatibility checks, discovery, or library
  lifetime.
- **Historical status:** treat `docs/incomplete-handoff.md` as a historical snapshot. Derive current
  status from code and tests instead of copying its milestone or test counts.

## Architectural invariants

### Boundaries

- Dependencies point inward. `pi-core` owns foundational values; `pi-plugin` owns executable
  contracts (plus an opt-in, default-off `ratatui` feature backed by `ratatui-core` +
  `ratatui-widgets` with zero `crossterm` or terminal I/O), not product policy, filesystem
  discovery, vendor routing, session storage, or terminal setup/event-loop ownership.
- Terminal setup, alternate-screen control, raw input decoding, clipboard/OSC emission, and the
  Ratatui draw loop stay in `apps/pi-cli`. Both first-party (`pi-plugin-tidy`) and external native
  `cdylib` TUI plugins implement `pi_plugin::ratatui::TuiPlugin` against `pi-plugin` (`features = ["ratatui"]`)
  while keeping `apps/pi-cli` a thin, plugin-agnostic terminal shell.
- Put policy in the module that owns the concept. Keep app wiring thin; avoid command-name,
  provider-name, tool-name, or skill-name switches in generic runtimes.

### Plugins and reload

- Use one `pi-plugin::Plugin` instance for Agent/tool/command and Session lifecycle callbacks.
  Keep provider/catalog plugins (`ProviderPlugin`) independent. The same `PluginDriver` directly
  dispatches both callback families, with Session metadata supplied as context parameters.
- Registration happens while building a generation. Registries are immutable after publication,
  duplicate identities fail construction, and hooks run in registration order.
- Every product plugin must be reloadable through a factory-backed next generation. Prepare and
  validate the complete generation before swapping it; a failed reload keeps the previous
  generation intact. Never mutate live registries in place.
- Native dynamic-library loading stays behind the existing fallible generation factory seams. A
  dynamic library exports exactly one unified Plugin or ProviderPlugin (optionally exporting a
  companion `TuiPlugin` handle from the same `Arc<Self>` via `#[pi_plugin::native_plugin(ratatui)]`);
  package metadata and pinned-library lifetime remain loader concerns rather than a fourth lifecycle.
- Provider plugins own provider implementations, routing overlays, and their model catalog entries.
  Keep the frozen `ModelRuntime` as the generation-local query surface; do not reintroduce a
  separate model-plugin lifecycle for catalog registration alone.
- `SkillsPlugin` owns skill roots, discovery, parsing, collisions, catalog prompt contribution, and
  `/skill:<name>` commands. Generic resources and prompt assembly remain skill-agnostic.

### Domain composition

- `crates/pi` (with `crates/pi-macros`) owns the single-crate, domain-neutral programmable SDK
  (`Client`, `Catalog`, `Agent`, `AgentHarness`, `#[pi::tool]`), free of Project or Workspace APIs.
  `domains/coding` owns Coding defaults, local disk discovery, and Coding-specific plugins under
  `domains/coding/plugins/` (including `pi-plugin-workspace` for Projects/worktrees and local
  filesystem/shell tools); apps enter through `pi-coding`.
- Keep generic runtime/session Modules independent of Coding discovery and defaults. Inject
  prompt, shell and compaction strategies through their existing Interfaces.
- Cross-domain providers and generic orchestration features remain independently reusable under `plugins/`.

### Models and prompts

- `models.json` owns registered model/provider catalog and request routing. Keep credentials and
  environment expansion request-time only.
- Initial model priority is explicit request, restorable session model, catalog default, then
  runtime fallback. Keep this policy in `AgentSessionOptions` / `InitialModelRequest`, outside the
  catalog loader.
- Generation-time prompt changes flow through plugin hooks. Prompt contributions are run-local and
  must not mutate the reusable base prompt.

### Sessions

- Preserve the Pi v4 JSONL schema, shared mutation sequence, tree/lane semantics, and provider
  projection rules. Unknown agent-message wire extensions must survive replay.
- A new `AgentSession` exists in memory immediately, and its JSONL file materializes on the first
  user or assistant message (`message_end`). Quit-before-prompt and shell-only use leave no resume
  entry. Reloading an unsaved session reuses its in-memory log; an unsaved session cannot be forked.
- Persist every assistant tool call with its matching tool result before the next provider request.
  Recovery and context projection must never emit a dangling tool call.
- Session plugins receive lifecycle events; executable plugin code and resources are rebuilt, not
  deserialized from session data.

### Product UI

- Drive every frontend mode from the same `AgentSessionRuntime` and semantic product-event stream.
  Provider errors, tool failures, queues, reloads, and resumed history must remain visible without
  writing application output outside the TUI renderer.
- Fullscreen alternate-screen mode is the default. Preserve main-screen opt-out, Unicode/IME input,
  copy selection, transcript scrolling, registered `/model`, `/resume`, and `/skill:` selectors,
  and shell shorthand.
- Keep user, assistant, tool, error, and working entries semantically distinct while using shared
  spacing and alignment rules. Prefer tests of layout relationships over terminal-specific pixel
  assumptions.

## Open boundaries

- Project native plugins use the existing project trust service before loading; future project
  settings and packages must consume that same decision. Match Pi by leaving
  `AGENTS.md`/`CLAUDE.md` context discovery independent of trust; trust gates project `.pi`
  resources and project skills, not tool execution.
- Filesystem tools follow Pi path semantics: resolve relative paths from cwd, expand `~`, and allow
  absolute or parent-relative paths outside cwd. Operating-system permissions are the boundary;
  do not introduce a `readable_roots` sandbox as part of project trust.
- The reducer reconstructs interrupted session state, but full operation replay/recovery execution
  orchestration is still separate from the live runtime.
- Native plugin packaging is local and version-locked; signed content-addressed installation and a
  remote registry are not implemented. Inspect Farm's loader and lifetime model under
  `legacy/farm/crates/node/src/plugin_adapters/rust_plugin_adapter` and its build/distribution
  conventions under `legacy/farm/packages/plugin-tools` before changing the ABI, manifest/version
  checks, or unload seam.

## Change workflow

1. Locate the owning Rust module and the matching Pi source. State whether the change is conformance
   or a deliberate Rust/product divergence.
2. Write or identify a focused regression at the owning seam. For cross-layer behavior, add the
   smallest integration test that proves the handoff between layers.
3. Implement in the deepest owning module, then adapt outward. Preserve unrelated work in the
   worktree and keep protocol/storage compatibility explicit.
4. Update `docs/architecture.md` when an architectural invariant, lifecycle, persistence rule, or
   deliberate Pi divergence changes.
5. Validate proportionally, starting at the owning seam and expanding only when the change invalidates
   broader evidence:

   - **Iteration:** run the smallest regression that exercises the edited interface, plus a targeted
     `cargo check -p <package>` when compilation coverage is useful. Keep this loop fast.
   - **Default completion:** run affected-package tests and targeted Clippy for changed Rust packages,
     then `cargo fmt --all -- --check` and `git diff --check`. If `packages/pi` changed, run its typecheck
     and relevant Node tests. Add native-bridge or PTY checks only when the Node/NAPI or terminal UI seam
     changed.
   - **Documentation only:** use `git diff --check` plus relevant link/path or generated-doc checks. Rust
     tests are not required unless the documentation change accompanies executable behavior.
   - **Full workspace:** run the full gates when the user requests them; before a requested
     commit/PR/merge/release; or after changing foundational/public contracts, session wire or
     persistence, generation lifecycle, native ABI/loading, workspace dependency/features, or another
     seam with broad transitive impact. Also expand to full when focused evidence suggests spillover.

   A successful check remains valid across follow-up turns while its code inputs, configuration, and
   toolchain are unchanged. Rerun only checks invalidated by later edits; do not mechanically repeat a
   green full-workspace run for an unrelated follow-up. Report which tier ran and any broader gates not
   run. CI remains the authoritative full-workspace gate.

   The full gates are:

   ```text
   cargo fmt --all -- --check
   cargo test --workspace
   cargo clippy --workspace --all-targets -- -D warnings
   git diff --check
   ```

For real-provider checks, keep credentials out of source, logs, fixtures, and distribution
artifacts. Deterministic scripted-provider tests remain the default validation path.

<!-- gitnexus:start -->
# GitNexus — Code Intelligence

This project is indexed by GitNexus as **pi-rs** (27449 symbols, 81537 relationships, 634 execution flows).

> Index stale? Run `node .gitnexus/run.cjs analyze --index-only` from the project root — it auto-selects an available runner. No `.gitnexus/run.cjs` yet? Bootstrap with `npx`, `bunx`, or `pnpm dlx` — e.g. `bunx gitnexus@latest analyze` (npm 11 npx crash; #1939).

## Always Do

- **MUST run impact before editing.** Use `impact({target: "symbolName", direction: "upstream"})` or `node .gitnexus/run.cjs impact "symbolName" --direction upstream --repo .`; report callers, processes, and risk. Never substitute grep for graph analysis.
- **MUST analyze graph changes before committing.** Use `detect_changes({scope: "all"})` (MCP) or `node .gitnexus/run.cjs detect-changes --scope all --repo .` (CLI fallback). `partial: true` or `truncated: true` is not a clean check — a zero means unseen, not unaffected; re-run it. For regression review: `detect_changes({scope: "compare", base_ref: "main"})` or `node .gitnexus/run.cjs detect-changes --scope compare --base-ref "main" --repo .`.
- MUST warn on HIGH/CRITICAL `risk` pre-edit; never use `riskSharedAxes` to waive a HIGH/CRITICAL `risk` warning. Compare File/symbol: MCP File omits axes; Graph-RAG expands File.
- **MUST treat `risk: UNKNOWN` as unresolved, not as low.** An empty caller set is not evidence the symbol is unused — it can also mean the callers are not resolvable by the index (plain-object property access, dynamic dispatch, cross-language calls). `impact` pairs `UNKNOWN` with a `riskNote` saying so. Confirm with a text search before treating the symbol as safe to change or delete; do not proceed on the strength of a zero.
- **MUST use `query({search_query: "concept"})` for concepts/flows, `context({name: "symbolName"})` for a named symbol, or `impact` for blast radius, on read-only callers, dependencies, imports, or execution flow.** Graph first; text search only for empty/`UNKNOWN`/literals.
- For security review, `explain({target: "fileOrSymbol"})` lists taint findings (source→sink flows; needs `analyze --pdg`).

## Never Do

- NEVER edit a function, class, or method before MCP/CLI impact analysis.
- NEVER ignore HIGH or CRITICAL risk warnings from impact analysis, and never read `UNKNOWN` as an all-clear — it means the walk could not answer, which is the one verdict that requires confirming by other means.
- NEVER rename symbols with find-and-replace — use `rename` which understands the call graph.
- NEVER commit before MCP/CLI graph change analysis.

## Resources

| Resource | Use for |
| --- | --- |
| `gitnexus://repo/pi-rs/context` | Codebase overview, check index freshness |
| `gitnexus://repo/pi-rs/clusters` | All functional areas |
| `gitnexus://repo/pi-rs/processes` | All execution flows |
| `gitnexus://repo/pi-rs/process/{name}` | Step-by-step execution trace |

## CLI

| Task | Read this skill file |
| --- | --- |
| Understand architecture / "How does X work?" | `.claude/skills/gitnexus-exploring/SKILL.md` |
| Blast radius / "What breaks if I change X?" | `.claude/skills/gitnexus-impact-analysis/SKILL.md` |
| Trace bugs / "Why is X failing?" | `.claude/skills/gitnexus-debugging/SKILL.md` |
| Rename / extract / split / refactor | `.claude/skills/gitnexus-refactoring/SKILL.md` |
| Tools, resources, schema reference | `.claude/skills/gitnexus-guide/SKILL.md` |
| Index, status, clean, wiki CLI commands | `.claude/skills/gitnexus-cli/SKILL.md` |

<!-- gitnexus:end -->
