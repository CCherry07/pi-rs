# System Prompt Legacy Pi Conformance Design

## Intent and Why

Align `pi-rs` system-prompt construction, MCP/namespace prompt behavior, forced-prompt section persistence, path formatting, and first-party extension prompt hooks with the current `legacy/pi` oracle (`800bd82733d8ef7bbface0d9dc687b9bb857af19`).

Today, `pi-rs`'s 10 core tool declarations and 16 base prompt scenarios already match `legacy/pi` verbatim, but live Coding sessions still diverge in five places:

1. `pi-plugin-mcp` appends `<mcp_servers>` by returning `BeforeAgentStartPatch { system_prompt: Some(...) }` instead of mutating `systemPromptOptions.sections["mcp_servers"]`, forcing an opaque prompt and bypassing `SystemMessage.sections` persistence whenever an indirect MCP server is configured.
2. `pi-agent` appends `\n\nInstructions for tools in namespace ...` from `ToolNamespace.instructions` on every request, whereas `legacy/pi` never injects namespace instructions into the system prompt.
3. Forced prompts (`forceSystemPrompt` or `before_agent_start` returning `system_prompt`) set `sections: None` and skip persisting underlying `SystemMessage.sections` deltas to the session transcript, whereas `legacy/pi` still diffs and persists structured sections while projecting the forced text onto the outgoing request.
4. `pi-rs` normalizes backslashes to `/` in `<docs>`, `<project_instructions path="...">`, and skill `<location>`, whereas `legacy/pi` only normalizes `<cwd>`.
5. First-party extensions (`HERMES.md` preempting `AGENTS.md` when memory is enabled, plus `WorkspacePlugin` and parent `SubagentsPlugin` returning `system_prompt: Some(...)`) override `legacy/pi` context discovery or force opaque prompts unnecessarily.

## Goals, Non-Goals, and Anti-Goals

### Goals

- Refresh `domains/coding/tests/fixtures/prompt-conformance.json` to current `legacy/pi` HEAD so `scripts/sync-prompt-conformance.mjs --check` passes.
- Remove `ToolNamespace.instructions` system-prompt injection from `crates/pi-agent` (and its matching token estimate in `context_usage.rs`).
- Persist and diff `<mcp_servers>` through `options.sections["mcp_servers"]` in section-capable prompts, matching `legacy/pi/packages/coding-agent/src/extensions/mcp/index.ts`.
- Keep diffing and persisting underlying structured `SystemMessage.sections` in the session transcript on forced-prompt runs without persisting the forced prompt string itself.
- Normalize path separators with `slash_path` only in `<cwd>`; preserve native OS path display in `<docs>`, `<project_instructions path="...">`, and `<location>`.
- Match `legacy/pi` `<project_context>` candidates strictly (`AGENTS.override.md`, `AGENTS.md`, `AGENTS.MD`, `CLAUDE.md`, `CLAUDE.MD`) by removing `HERMES.md` preemption (`Builder call`: removed rather than kept as a trailing fallback so repository context discovery has one rule regardless of `features.memory`).
- Route static first-party prompt blocks (`WorkspacePlugin` and parent-session `SubagentsPlugin` guidance) through named `options.sections` (`"workspace"` and `"subagents"`) when `event.prompt_state` exposes `sections`.

### Non-Goals

- Removing or disabling opt-in `pi-rs` features (`memory`, `subagents`, `hashline`, `schedule`, multi-root `workspace`, `pi-daemon`).
- Changing `pi-daemon`'s dedicated unattended wakeup prompt reshaping under `domains/daemon`.
- Altering `ProviderRequest` wire contracts consumed by provider plugins.

### Anti-Goals

- Writing dynamic per-turn `HermesMemoryPlugin` external memory prefetches into persistent `.jsonl` `SystemMessage.sections`.
- Double-wrapping XML tags (such as `<mcp_servers><mcp_servers>...</mcp_servers></mcp_servers>`) when writing to `options.sections`.
- Breaking generic `crates/pi` SDK consumers that use `SystemPrompt::Final` (where `event.prompt_state` is `None` or has no `sections` map).

## Constraints

- `crates/pi-core`, `crates/pi-plugin`, `crates/pi-agent`, `crates/pi-runtime`, `crates/pi-session`, and `crates/pi` remain domain-neutral and free of `pi-coding` dependencies (`crates/pi/tests/dependency_graph.rs`).
- Pi v4 `.jsonl` session wire compatibility and `prompt::oracle_tests` (`sections.is_none() == options.force_system_prompt.is_some()` for `buildSystemPromptState`) must remain intact.

## Approaches Considered

### Approach A (Selected): Strict Core/MCP Parity + Static Extensions in `sections` + Dynamic Memory Transient

- Align all five core behaviors (`mcp_servers` section, remove `namespace_prompt`, forced-prompt transcript section diffing, native OS paths outside `<cwd>`, remove `HERMES.md` preemption, refresh oracle fixture).
- Move static extension prompt blocks (`WorkspacePlugin` and parent `SubagentsPlugin` `PARENT_GUIDANCE`) into `options.sections["workspace"]` and `options.sections["subagents"]` when `prompt_state` supports `sections` (with `system_prompt` append fallback for `SystemPrompt::Final`).
- Keep `HermesMemoryPlugin` (which prefetches per-turn external memories based on the latest user message) and child subagent profile prompts on the transient forced-prompt path, relying on the fixed forced-prompt transcript diffing so underlying `<skills>` / `<mcp_servers>` / `<workspace>` / `<subagents>` section updates still persist cleanly.

### Approach B (Rejected): Move All Extensions Including `HermesMemoryPlugin` into `sections`

- Same core fixes as Approach A, plus writing `HermesMemoryPlugin` output into `options.sections["memory"]`.
- Rejected because per-turn external memory prefetch changes across user prompts and would append a persistent `SystemMessage.sections` delta to the session `.jsonl` on nearly every turn.

## Detailed Design

1. **Remove namespace instructions from `pi-agent`**
   - Delete `crates/pi-agent/src/namespace_prompt.rs` and remove `mod namespace_prompt;` from `crates/pi-agent/src/lib.rs`.
   - Pass `system_prompt.to_string()` directly into `ProviderRequest.system_prompt` in `crates/pi-agent/src/agent_loop.rs`.
   - Remove the matching `"Instructions for tools in namespace ..."` token accounting block in `crates/pi-agent/src/context_usage.rs`.
   - Update `domains/coding/tests/integration/mcp_deferred.rs` to assert that `ToolNamespace.instructions` is *not* injected into provider requests even after `tool_search` activates deferred tools.

2. **Preserve transcript `sections` updates during forced-prompt runs and add transient `RunSystemPrompt` overlays**
   - Add `transcript_sections: Option<Vec<(String, String)>>` to `pi_runtime::PromptOutput` and `pi_plugin::RenderedSystemPrompt` (defaulting to `sections.clone()` when unset).
   - In `domains/coding/src/prompt/mod.rs` (`render_options`), keep `PromptOutput.sections = None` when `options.force_system_prompt.is_some()` (preserving `buildSystemPromptState` oracle parity), while always populating `PromptOutput.transcript_sections = Some(build_system_prompt_sections(&options)?)` (matching `legacy/pi` `AgentSession._preparePromptAndToolLoadout` calling `buildSystemPromptSections(options)` directly).
   - Add a non-persisted transient overlay to `pi_plugin::RunSystemPrompt` (optional base-prompt transform + trailing suffix list, plus a flag to suppress parent `section_update` persistence when a child subagent replaces the base prompt) that **survives `state.with_options(...)` and `state.with_active_tools(...)` without setting `options["forceSystemPrompt"]`**, and is cleared only when an extension explicitly calls `state.with_text(...)` (`BeforeAgentStartPatch { system_prompt: Some(...) }`):
     - `HermesMemoryPlugin` (registered before `SubagentsPlugin`, `McpProductPlugin`, JS hooks, and `WorkspacePlugin`) attaches its non-persisted memory block via `state.with_transient_suffix(addition)` when `event.prompt_state` is `Some`, instead of setting `forceSystemPrompt`. Downstream `options.sections` edits (`subagents`, `mcp_servers`, JS hooks, `workspace`) therefore continue rendering into `state.text()` and persisting to `.jsonl`, while the memory suffix stays out of `.jsonl` and is projected onto `ProviderRequest.system_prompt`.
     - Assigned child subagent sessions (`SubagentsPlugin` with `assignment.is_some()`) attach their profile specialization (`specialized_system_prompt` + collaboration identity + optional nested `PARENT_GUIDANCE`) via `state.with_transient_transform(...)` (suppressing unspecialized parent `SystemMessage.sections` persistence on the child's `.jsonl`) when `event.prompt_state` is `Some`. Downstream `McpProductPlugin` and `WorkspacePlugin` edits to `options["sections"]` (`<mcp_servers>` and `<workspace>`) render after `<cwd>`, so `specialized_system_prompt` retains `<skills>`, `<cwd>`, `<mcp_servers>`, `<workspace>`, and inherited read-only Hermes memory in the child's outgoing `ProviderRequest.system_prompt`.
     - `RunSystemPrompt::is_forced()` returns `true` whenever `text_override.is_some() || rendered.forced || has_transient_overlay`, and `RunSystemPrompt::with_text` clears transient steps while preserving `suppress_section_updates`. In `crates/pi-agent/src/agent_loop.rs`, when `prompt.is_forced() && prompt.has_sections()`, `request_messages` collapses all `Message::System` entries into a single leading `Message::System` carrying `content: prompt.text()`, `sections: []`, and `tools_added: SystemMessage::current_tools(&request_messages)` with `ProviderRequest.system_prompt = ""`, matching `legacy/pi`'s `_installAgentForcedPromptProjection` (`agent-session.ts:1907-1921`). Non-section runtimes keep `ProviderRequest.system_prompt = prompt.text()` while preserving tool-declaration `Message::System` entries.
     - `DaemonSessionPlugin` (`domains/daemon/src/host/wakeup_prompt.rs`) uses `with_transient_transform("daemon:wakeup", true, ...)` when `event.prompt_state` is `Some`, preserving downstream `WorkspacePlugin` sections while suppressing un-reshaped interactive TUI `<docs>`/`<cwd>` `transcript_sections` from daemon `.jsonl` journals.
   - `RunSystemPrompt::section_update` diffs against `self.rendered.transcript_sections.as_ref().or(self.rendered.sections.as_ref())` (unless suppressed by a child subagent or daemon wakeup transform), so structured section deltas made before or alongside an explicit forced prompt or Hermes transient suffix still persist into `Message::System` in the transcript without persisting forced or transient text.

3. **Route `mcp_servers`, `workspace`, and parent `subagents` through `options.sections`**
   - Preserve the existing generation `plugin_order` in `domains/coding/src/generation/composition.rs` (pinned by `domains/coding/tests/integration/features.rs`).
   - When `event.prompt_state` is `Some(state)` and its serialized JSON options object contains `"sections"` (even when `forceSystemPrompt` is set, so `transcript_sections` remain complete across plugin registration order without changing the forced `text()`):
     - **`pi-plugin-mcp`** (`plugins/features/pi-plugin-mcp/src/product/directory.rs` and `plugin.rs`): set `options["sections"]["mcp_servers"] = section` when `Some(section)`, or remove `"mcp_servers"` from `options["sections"]` when `None`. When `prompt_state` has no `"sections"` and is not explicitly forced, append via `with_transient_suffix` (falling back to `system_prompt` append only when `event.prompt_state` is `None`).
     - **`pi-plugin-workspace`** (`domains/coding/plugins/features/pi-plugin-workspace/src/plugin.rs`): write non-empty joined workspace blocks into `options["sections"]["workspace"]` (or remove `"workspace"` when empty), using `with_transient_suffix` when `prompt_state` has no `"sections"` and is not explicitly forced.
     - **`pi-plugin-subagents`** (`plugins/features/pi-plugin-subagents/src/lib.rs`): inspect `event.active_tools` (respecting prior `before_agent_start` tool-selection edits); for parent runs (`assignment.is_none()`), set `options["sections"]["subagents"] = PARENT_GUIDANCE` when `spawn_agent` is active or remove `"subagents"` when inactive, using `with_transient_suffix` when `prompt_state` has no `"sections"` and is not explicitly forced. Assigned child subagent sessions use the transient transform overlay above.
   - Ensure `PromptContribution` entries returned or rendered for these sections continue attributing tokens accurately without duplicating text.

4. **Align path separators and `<project_context>` file discovery**
   - In `domains/coding/src/prompt/render.rs`, `domains/coding/src/prompt/mod.rs`, `domains/coding/plugins/features/pi-plugin-workspace/src/context.rs`, and `plugins/features/pi-plugin-skills/src/lib.rs`: keep `slash_path(&options.cwd)` for `<cwd>`, and use native OS path display (`path.display()` / `to_string_lossy()`) everywhere else (`documentation_prompt`, `render_project_context`, `CodingSystemPrompt::prepare` memory-file contributions, `pi-plugin-workspace` `<project_instructions>` / `<workspace_instructions>`, `format_skills_for_prompt` `<location>`, and `/skill:<name>` `render_skill_invocation`).
   - In `domains/coding/src/prompt/resources.rs` (and caller `domains/coding/src/generation/composition.rs`): remove `include_hermes_context` and `"HERMES.md"` from `load_context_from_dir`, leaving `CONTEXT_CANDIDATES` (`AGENTS.override.md`, `AGENTS.md`, `AGENTS.MD`, `CLAUDE.md`, `CLAUDE.MD`) identical to `legacy/pi`. Update `pi-plugin-memory-hermes` `/memory` help prose if it claims `HERMES.md` is auto-loaded as repository context.

5. **Refresh `prompt-conformance.json` and architecture docs**
   - Run `scripts/sync-prompt-conformance.mjs` against `legacy/pi` HEAD and verify `--check`.
   - Update `docs/architecture.md` where prompt section handling or context file discovery is described.

## What Is Left to the Builder

- Exact helper placement for mutating `options["sections"][key]` on `RunSystemPrompt` (e.g., a small domain-neutral JSON helper or method on `RunSystemPrompt` in `pi-plugin` to avoid repeating `serde_stacker` boilerplate across `SkillsPlugin`, `McpProductPlugin`, `WorkspacePlugin`, and `SubagentsPlugin`).
- Updating existing unit/integration tests that previously asserted `namespace_prompt` output or `HERMES.md` priority, and adding focused regressions for `<mcp_servers>` section persistence and forced-prompt section diffing.

Behavior oracle:
- `legacy/pi/packages/coding-agent/src/core/system-prompt.ts`
- `legacy/pi/packages/coding-agent/src/core/agent-session.ts` (`_rebuildSystemPrompt`, `_preparePromptAndToolLoadout`, `_installAgentForcedPromptProjection`)
- `legacy/pi/packages/coding-agent/src/core/resource-loader.ts` (`loadContextFileFromDir`, `discoverSystemPromptFile`, `discoverAppendSystemPromptFile`)
- `legacy/pi/packages/coding-agent/src/core/skills.ts` (`formatSkillsForPrompt`)
- `legacy/pi/packages/coding-agent/src/extensions/mcp/index.ts` (`renderServersSection`, `before_agent_start`)
- `legacy/pi/packages/coding-agent/src/extensions/tool-search/tool.ts`
