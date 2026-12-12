# System Prompt Legacy Pi Conformance Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Align `pi-rs` Coding system-prompt assembly, MCP/namespace behavior, forced-prompt section persistence, path separators, `<project_context>` discovery, and first-party extension prompt hooks with `legacy/pi` (`800bd82733d8ef7bbface0d9dc687b9bb857af19`).

**Architecture:** Remove `pi-agent` namespace instruction injection, keep native OS path separators outside `<cwd>`, drop `HERMES.md` preemption from `<project_context>`, and separate `PromptOutput.transcript_sections` plus non-persisted `RunSystemPrompt` transient overlays from explicit `forceSystemPrompt` overrides. Route static extension blocks (`mcp_servers`, `workspace`, parent `subagents`) through `options.sections` while keeping dynamic `HermesMemoryPlugin` suffixes and child subagent profile transforms on the transient overlay so generation `plugin_order` and `.jsonl` incremental section caching both remain intact.

**Tech Stack:** Rust (`pi-agent`, `pi-plugin`, `pi-runtime`, `pi-coding`, `pi-plugin-skills`, `pi-plugin-mcp`, `pi-plugin-workspace`, `pi-plugin-subagents`, `pi-plugin-memory-hermes`), Node.js oracle script (`scripts/sync-prompt-conformance.mjs`).

**Spec:** `docs/superpowers/specs/2026-12-12-system-prompt-legacy-conformance-design.md`

## Global Constraints

- Core crates (`pi-core`, `pi-plugin`, `pi-agent`, `pi-runtime`, `pi-session`, `pi`) must remain domain-neutral with zero dependencies on `pi-coding` (`crates/pi/tests/dependency_graph.rs`).
- Preserve the generation `plugin_order` in `domains/coding/src/generation/composition.rs` pinned by `domains/coding/tests/integration/features.rs`.
- Preserve `PromptOutput.sections.is_none() == options.force_system_prompt.is_some()` for `buildSystemPromptState` parity in `domains/coding/src/prompt/oracle_tests.rs`.
- Never double-wrap XML tags when writing to `options["sections"][name]`; `domains/coding/src/prompt/render.rs` already wraps every non-`preamble` section in `<{name}>\n{content}\n</{name}>`.
- Preserve generic `crates/pi` SDK fallback (`SystemPrompt::Final`, where `event.prompt_state` is `None` or lacks `"sections"`).
- Follow `AGENTS.md`: run `node .gitnexus/run.cjs impact "<symbol>" --direction upstream --repo .` before editing existing functions/types, and only create git commits when explicitly requested by the user (running `node .gitnexus/run.cjs detect-changes --scope all --repo .` beforehand).

## Review Focus

- Deactivating a previously active dynamic section (`mcp_servers` empty, `spawn_agent` deselected via `set_active_tools`, or workspace section becoming empty) must emit a `None` removal delta in `SystemMessage.sections` rather than leaving stale prompt text active.
- Enabling `HermesMemoryPlugin` alongside `McpProductPlugin`, `SubagentsPlugin`, and multi-root `WorkspacePlugin` must render `<subagents>`, `<mcp_servers>`, `<workspace>`, and the Hermes memory block together in `ProviderRequest.system_prompt` while persisting zero Hermes memory text into `.jsonl` `SystemMessage.sections`.
- An explicit `{ systemPrompt: "exact forced prompt" }` returned by a JS or native `before_agent_start` hook after `HermesMemoryPlugin` must deliver `"exact forced prompt"` verbatim (with neither Hermes suffixes nor trailing `<mcp_servers>`/`<workspace>` appended) while still persisting underlying `transcript_sections` deltas.
- An assigned child subagent (`inherit_project_context = false`) running in a workspace with indirect MCP servers, multi-root workspace config, and Hermes memory must omit `<project_context>` and parent `<subagents>` guidance, retain `<skills>`, `<cwd>`, `<mcp_servers>`, `<workspace>`, inherited read-only memory, and collaboration identity in `ProviderRequest.system_prompt`, and skip persisting unspecialized parent `SystemMessage.sections` into the child's journal.
- A repository containing both `HERMES.md` and `AGENTS.md` with `features.memory = true` must load `AGENTS.md` into `<project_context>` and ignore `HERMES.md`.

---

### Task 1: Remove `ToolNamespace.instructions` Prompt Injection from `pi-agent`

**Files:**
- Delete: `crates/pi-agent/src/namespace_prompt.rs`
- Modify: `crates/pi-agent/src/lib.rs:1-15`
- Modify: `crates/pi-agent/src/agent_loop.rs:754-764`
- Modify: `crates/pi-agent/src/context_usage.rs:95-145`
- Test: `crates/pi-agent/src/agent_loop/tests/` (or `crates/pi-agent/src/tests.rs`)

**Interfaces:**
- Produces: `ProviderRequest.system_prompt` carries only `system_prompt.to_string()` with no `"Instructions for tools in namespace ..."` suffix; `context_usage` attributes tokens solely from `request.system_prompt` + `Message::System` and registered `PromptContribution`s.

- [ ] **Step 1: Write the failing test in `crates/pi-agent`**

Add a unit test registering an active tool with `ToolDiscovery { namespace: Some(ToolNamespace { name: "mcp__docs".into(), aliases: vec![], description: None, instructions: Some("Never leak into system prompt.".into()) }), .. }` and asserting:
```rust
assert_eq!(captured_request.system_prompt, "base system prompt");
assert!(!captured_request.system_prompt.contains("Instructions for tools in namespace"));
let usage = agent.context_request_usage().expect("usage recorded");
assert!(!usage.categories.iter().flat_map(|c| &c.items).any(|i| i.name.contains("instructions")));
```

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p pi-agent namespace`
Expected: FAIL because `ProviderRequest.system_prompt` currently appends `\n\nInstructions for tools in namespace \`mcp__docs\`:\nNever leak into system prompt.`.

- [ ] **Step 3: Remove `namespace_prompt` from `crates/pi-agent`**

Run `node .gitnexus/run.cjs impact "with_instructions" --direction upstream --repo .`, then:
- Delete `crates/pi-agent/src/namespace_prompt.rs` and remove `mod namespace_prompt;` from `crates/pi-agent/src/lib.rs`.
- In `crates/pi-agent/src/agent_loop.rs`, set `system_prompt: system_prompt.to_string(),`.
- In `crates/pi-agent/src/context_usage.rs`, remove `namespace_sources` construction and iterate over `contributions.iter().filter(|source| !source.text.is_empty())` directly.

- [ ] **Step 4: Run `pi-agent` tests to verify they pass**

Run: `cargo test -p pi-agent`
Expected: PASS.

---

### Task 2: Add `transcript_sections`, `set_section`, and Transient Overlays to `RunSystemPrompt`

**Files:**
- Modify: `crates/pi-plugin/src/prompt.rs:1-175`
- Modify: `crates/pi-runtime/src/prompt.rs:113-270`
- Test: `crates/pi-plugin/src/prompt.rs` (`#[cfg(test)] mod tests`)

**Interfaces:**
- Produces:
  - `pi_runtime::PromptOutput::transcript_sections: Option<Vec<(String, String)>>`
  - `pi_plugin::RenderedSystemPrompt::transcript_sections: Option<Vec<(String, String)>>`
  - `pi_plugin::RunSystemPrompt::is_explicitly_forced(&self) -> bool`
  - `pi_plugin::RunSystemPrompt::is_forced(&self) -> bool`
  - `pi_plugin::RunSystemPrompt::set_section(&self, name: &str, content: Option<&str>) -> Result<Option<Self>, String>`
  - `pi_plugin::RunSystemPrompt::with_transient_suffix(&self, suffix: impl Into<String>) -> Self`
  - `pi_plugin::RunSystemPrompt::with_transient_transform(&self, id: impl Into<String>, suppress_section_updates: bool, transform: Arc<dyn Fn(&str) -> String + Send + Sync>) -> Self`

- [ ] **Step 1: Write failing unit tests in `crates/pi-plugin/src/prompt.rs`**

Add unit tests covering:
1. `set_section("mcp_servers", Some("server list"))` inserts `"mcp_servers"` into `options["sections"]` while preserving existing non-alphabetical `"sections"` key order (e.g. `"z_extra"` before `"a_extra"`), re-renders `text()`, emits `("mcp_servers", Some("<mcp_servers>\nserver list\n</mcp_servers>"))` from `section_update`, and `set_section("mcp_servers", None)` removes it and emits `("mcp_servers", None)`.
2. `set_section` returns `Ok(None)` when `options` has no `"sections"` object or when `is_explicitly_forced()` is `true`.
3. `with_transient_suffix("memory block")` leaves `is_explicitly_forced() == false`, sets `is_forced() == true`, survives a subsequent `set_section("workspace", Some("roots"))` so `text()` contains both `<workspace>` and `"memory block"`, and is excluded from `section_update`.
4. Calling `with_text("exact forced prompt")` after `with_transient_suffix` clears the transient overlay so `text() == "exact forced prompt"`, `set_section` returns `Ok(None)`, and `section_update` still diffs `transcript_sections`.
5. Calling `with_transient_transform("subagent:child-1", true, Arc::new(|base| base.replace("parent", "child")))` dynamically transforms future `set_section` renders in `text()` and suppresses `section_update` (`None`).

- [ ] **Step 2: Run `pi-plugin` tests to verify compilation/test failure**

Run: `cargo test -p pi-plugin prompt::tests`
Expected: FAIL (missing fields and methods).

- [ ] **Step 3: Implement `transcript_sections`, `set_section`, and transient overlay in `crates/pi-plugin/src/prompt.rs` and `crates/pi-runtime/src/prompt.rs`**

Run `node .gitnexus/run.cjs impact "RunSystemPrompt" --direction upstream --repo .`, then:
- Add `pub transcript_sections: Option<Vec<(String, String)>>` to `RenderedSystemPrompt` (included in `PartialEq`) and `pi_runtime::PromptOutput`; in `GenerationPromptResolver::render_with`, populate `transcript_sections: output.transcript_sections.or_else(|| output.sections.clone())`.
- Store `overlay: TransientOverlay` and cached `composed_text: Option<String>` on `RunSystemPrompt` (recomputing `composed_text` whenever `rendered` or `overlay` changes so `pub fn text(&self) -> &str` continues returning `&str` with zero signature breakage). Compare transform identity in `PartialEq` by `(id, suppress_section_updates, Arc::ptr_eq)`.
- Implement `set_section` in `crates/pi-plugin/src/prompt.rs` without adding new crate dependencies to `pi-plugin`: decode top-level `options` and its `"sections"` entry as ordered `Vec<(String, Box<RawValue>)>` maps via `serde::de::MapAccess` (leaving all other fields as untouched `Box<RawValue>` slices and preserving exact `"sections"` insertion order even when `serde_json/preserve_order` is disabled). Return `Ok(None)` when `self.is_explicitly_forced()` or when `"sections"` is absent or not a JSON object.
- In `with_text`, clear `overlay` and `composed_text`.
- In `section_update`, return `None` when `overlay.suppress_section_updates` is `true`; otherwise diff against `self.rendered.transcript_sections.as_ref().or(self.rendered.sections.as_ref())`.

- [ ] **Step 4: Run `pi-plugin` and `pi-runtime` tests to verify they pass**

Run: `cargo test -p pi-plugin -p pi-runtime`
Expected: PASS.

---

### Task 3: Align Coding Prompt Rendering, Paths, `<project_context>` Discovery, Forced Section Persistence, and Oracle Fixture

**Files:**
- Modify: `domains/coding/src/prompt/mod.rs:120-218`
- Modify: `domains/coding/src/prompt/render.rs:145-250`
- Modify: `domains/coding/src/prompt/resources.rs:13-199, 456-486`
- Modify: `domains/coding/src/generation/composition.rs:507-512`
- Modify: `plugins/features/pi-plugin-skills/src/lib.rs:1891-1931`
- Modify: `domains/coding/tests/fixtures/prompt-conformance.json`
- Test: `domains/coding/src/prompt/tests.rs`, `domains/coding/src/prompt/oracle_tests.rs`, `domains/coding/src/prompt/resources.rs`

**Interfaces:**
- Consumes: `pi_runtime::PromptOutput::transcript_sections` from Task 2.
- Produces: `CodingPromptRenderer` always populates `PromptOutput.transcript_sections`; native OS path formatting outside `<cwd>`; strict 5-file `CONTEXT_CANDIDATES` (`AGENTS.override.md`, `AGENTS.md`, `AGENTS.MD`, `CLAUDE.md`, `CLAUDE.MD`); synced `prompt-conformance.json`.

- [ ] **Step 1: Write failing tests in `domains/coding/src/prompt/resources.rs` and `domains/coding/src/prompt/tests.rs`**

1. Replace `hermes_md_is_the_preferred_repository_context_file` in `domains/coding/src/prompt/resources.rs` with `hermes_md_is_ignored_in_favor_of_legacy_pi_context_candidates`, writing both `HERMES.md` and `AGENTS.md` in `project` and asserting `load_resources(&options).context_files` selects `project.join("AGENTS.md")` with content `"agents"`.
2. In `domains/coding/src/prompt/tests.rs` (`mutable_hook_options_persist_section_deltas_and_resume_without_repeating_them`), extend `mode == 3` so `OptionsDispatcher` modifies `options["sections"]["forced_turn_delta"] = json!("persisted behind force")` while returning `"systemPrompt": "exact forced prompt"`, and assert that:
   - `request.system_prompt == "exact forced prompt"` (without `"persisted behind force"`),
   - the `.jsonl` file does NOT contain `"exact forced prompt"`, AND
   - the persisted `Message::System` on the branch DOES record `("forced_turn_delta", Some("<forced_turn_delta>\npersisted behind force\n</forced_turn_delta>"))`.

- [ ] **Step 2: Run targeted tests to verify they fail**

Run: `cargo test -p pi-coding --lib prompt::`
Expected: FAIL on both new assertions.

- [ ] **Step 3: Implement Coding prompt, resource discovery, path display, and fixture sync**

Run `node .gitnexus/run.cjs impact "load_resources" --direction upstream --repo .` and `node .gitnexus/run.cjs impact "render_options" --direction upstream --repo .`, then:
- In `domains/coding/src/prompt/mod.rs`:
  - Remove `use pi_utils::path::slash_path;` and use `file.path.to_string_lossy().into_owned()` in `CodingSystemPrompt::prepare` `PromptContribution`s.
  - In `render_options`, compute `let sections = build_system_prompt_sections(&options)?;` once; set `sections: options.force_system_prompt.is_none().then(|| sections.clone())` and `transcript_sections: Some(sections)`.
- In `domains/coding/src/prompt/render.rs`:
  - Keep `slash_path(&options.cwd)` for `"cwd"`, and replace `slash_path(...)` with `.to_string_lossy()` in `documentation_prompt` and `render_project_context`.
- In `plugins/features/pi-plugin-skills/src/lib.rs`:
  - In `format_skills_for_prompt`, replace `escape_xml(&slash_path(path))` with `escape_xml(&path.to_string_lossy())`.
- In `domains/coding/src/prompt/resources.rs` and `domains/coding/src/generation/composition.rs`:
  - Remove `include_hermes_context` / `default_hermes_context` and `"HERMES.md"` from `ResourceLoaderOptions` and `load_context_from_dir`.
- Run `node --import ./legacy/pi/packages/coding-agent/src/experimental/source-resolver.ts scripts/sync-prompt-conformance.mjs` to update `oracleRevision` in `domains/coding/tests/fixtures/prompt-conformance.json`.

- [ ] **Step 4: Verify conformance script and tests pass**

Run:
```bash
node --import ./legacy/pi/packages/coding-agent/src/experimental/source-resolver.ts scripts/sync-prompt-conformance.mjs --check
cargo test -p pi-coding --lib prompt::
cargo test -p pi-plugin-skills
```
Expected: All PASS.

---

### Task 4: Route MCP, Workspace, Subagents, and Hermes Memory Through Sections and Transient Overlays

**Files:**
- Modify: `plugins/features/pi-plugin-mcp/src/product/directory.rs:79-102`
- Modify: `domains/coding/plugins/features/pi-plugin-workspace/src/plugin.rs:305-445`
- Modify: `plugins/features/pi-plugin-subagents/src/lib.rs:175-226`
- Modify: `domains/coding/plugins/features/pi-plugin-memory-hermes/src/lib.rs:312-333`
- Modify: `domains/coding/plugins/features/pi-plugin-memory-hermes/src/commands/memory.rs:765-770`
- Modify: `domains/coding/tests/integration/mcp_deferred.rs:290-360`
- Modify: `docs/architecture.md`
- Test: `domains/coding/tests/integration/mcp_deferred.rs`, `domains/coding/plugins/features/pi-plugin-workspace/tests/workspace_plugin.rs`, `plugins/features/pi-plugin-subagents/tests/foreground.rs`, `domains/coding/tests/integration/features.rs`

**Interfaces:**
- Consumes: `RunSystemPrompt::{set_section, with_transient_suffix, with_transient_transform, is_explicitly_forced}` from Task 2.
- Produces:
  - `McpProductPlugin` writes `options.sections["mcp_servers"]` (with `SystemPrompt::Final` fallback).
  - `WorkspacePlugin` writes `options.sections["workspace"]` (with `SystemPrompt::Final` fallback).
  - `SubagentsPlugin` writes `options.sections["subagents"]` for parent sessions and uses `with_transient_transform(..., true, ...)` for assigned child sessions (with `SystemPrompt::Final` fallback).
  - `HermesMemoryPlugin` uses `with_transient_suffix` when `prompt_state` is present and not explicitly forced.

- [ ] **Step 1: Write failing integration tests across MCP, Workspace, Subagents, and Hermes composition**

1. In `domains/coding/tests/integration/mcp_deferred.rs`:
   - Replace `assert_loaded_instructions` with `assert!(!system_prompt(request).contains("Reference collection guidance."))` (verifying `ToolNamespace.instructions` never enters the prompt after `tool_search` loads deferred tools).
   - Assert the session snapshot's persisted `Message::System` contains a `"mcp_servers"` section entry.
2. Add a Coding integration test (in `domains/coding/tests/integration/features.rs`) exercising a session with **all** of `HermesMemoryPlugin` (non-empty `MEMORY.md`), `SubagentsPlugin` (`spawn_agent` active, then deactivated via `set_active_tools`), `McpProductPlugin` (indirect server), and a 2-root `WorkspaceSpec`:
   - Verify turn 1's outgoing `ProviderRequest.system_prompt` contains `<subagents>`, `<mcp_servers>`, `<workspace>`, and the `MEMORY.md` entry, while persisted `.jsonl` `Message::System.sections` contains `"subagents"`, `"mcp_servers"`, `"workspace"` and **not** the `MEMORY.md` text.
   - Verify deselecting `spawn_agent` on turn 2 appends a `("subagents", None)` section removal delta and omits `PARENT_GUIDANCE` from turn 2's request.
   - Verify spawning a child subagent (`scout`, `inherit_project_context = false`) delivers `<skills>`, `<cwd>`, `<mcp_servers>`, `<workspace>`, inherited read-only `MEMORY.md`, and `Collaboration identity:` in the child's `ProviderRequest.system_prompt` while omitting `<project_context>` and parent `<subagents>`, and persists zero `Message::System` entries with parent preambles in the child's session history.

- [ ] **Step 2: Run targeted integration tests to verify they fail**

Run: `cargo test -p pi-coding --test integration mcp_deferred features`
Expected: FAIL.

- [ ] **Step 3: Implement `set_section` and transient overlay routing in the four plugins and update docs**

Run `node .gitnexus/run.cjs impact "prompt_patch" --direction upstream --repo .`, then:
- **`plugins/features/pi-plugin-mcp/src/product/directory.rs` (`prompt_patch`)**:
  - Build `contributions` using `format!("<mcp_servers>\n{s}\n</mcp_servers>")` when `section` is `Some(s)`.
  - If `let Some(state) = &event.prompt_state` and `let Ok(Some(next)) = state.set_section("mcp_servers", section)`, return `BeforeAgentStartPatch { prompt_state: Some(next), prompt_contributions: contributions, ..Default::default() }`.
  - Otherwise, if `state.is_some_and(RunSystemPrompt::is_explicitly_forced)`, return `BeforeAgentStartPatch::default()` (never corrupt an extension's explicit `systemPrompt` override); if `prompt_state` is `None` or lacks `"sections"`, keep the existing `\n\n<mcp_servers>\n{s}\n</mcp_servers>` string append fallback.
- **`domains/coding/plugins/features/pi-plugin-workspace/src/plugin.rs` (`before_agent_start`)**:
  - Join `sections` with `"\n\n"` into `joined`. If `let Some(state) = &event.prompt_state`: if `let Ok(Some(next)) = state.set_section("workspace", (!joined.is_empty()).then_some(joined.as_str()))`, return `BeforeAgentStartPatch { prompt_state: Some(next), prompt_contributions: contributions, ..Default::default() }`; if `state.is_explicitly_forced()`, return `BeforeAgentStartPatch::default()`. Otherwise (no `"sections"`), keep the existing `system_prompt: Some(format!("{}\n\n{joined}", event.system_prompt))` fallback when `!joined.is_empty()`.
- **`plugins/features/pi-plugin-subagents/src/lib.rs` (`before_agent_start`)**:
  - Parent (`assignment.is_none()`): `let has_spawn = active_tools.iter().any(|t| t == "spawn_agent");`. Try `state.set_section("subagents", has_spawn.then_some(PARENT_GUIDANCE))`; if `is_explicitly_forced()`, return default; if `prompt_state` lacks `"sections"`, keep existing `system_prompt` append when `has_spawn`.
  - Assigned child (`assignment.is_some()`): if `let Some(state) = &event.prompt_state` and `!state.is_explicitly_forced()`, attach `state.with_transient_transform(format!("subagent:{agent_id}"), true, Arc::new(move |base| ...))` that runs `specialized_system_prompt(base, &profile)` and appends the collaboration identity line (+ `PARENT_GUIDANCE` when `profile.allow_nested_subagents && has_spawn`); otherwise fall back to `system_prompt: Some(prompt)`.
- **`domains/coding/plugins/features/pi-plugin-memory-hermes/src/lib.rs` (`before_agent_start`) & `src/commands/memory.rs`**:
  - When `!addition.is_empty()`: if `let Some(state) = &event.prompt_state`: if `state.is_explicitly_forced()`, return default; else return `BeforeAgentStartPatch { prompt_state: Some(state.with_transient_suffix(addition)), prompt_contributions, ..Default::default() }`. When `event.prompt_state.is_none()`, keep `system_prompt: Some(format!("{}\n\n{addition}", event.system_prompt))`.
  - In `src/commands/memory.rs:767`, update `"Repository instructions belong in HERMES.md or AGENTS.md"` to `"Repository instructions belong in AGENTS.md"`.
- **`docs/architecture.md`**:
  - Update the Coding prompt & workspace paragraphs to document `<mcp_servers>`, `<workspace>`, and parent `<subagents>` section routing, transient `RunSystemPrompt` overlays for Hermes memory and child subagents, and strict `legacy/pi` `AGENTS.*`/`CLAUDE.*` discovery.

- [ ] **Step 4: Run affected-package tests, clippy, formatting, and dependency graph checks**

Run:
```bash
cargo test -p pi-agent -p pi-plugin -p pi-runtime -p pi-plugin-skills -p pi-plugin-mcp -p pi-plugin-subagents -p pi-plugin-workspace -p pi-plugin-memory-hermes -p pi-coding
cargo test -p pi --test dependency_graph
cargo clippy -p pi-agent -p pi-plugin -p pi-runtime -p pi-plugin-skills -p pi-plugin-mcp -p pi-plugin-subagents -p pi-plugin-workspace -p pi-plugin-memory-hermes -p pi-coding --all-targets -- -D warnings
cargo fmt --all -- --check
git diff --check
```
Expected: All PASS with zero warnings.
