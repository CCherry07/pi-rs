# `domains/daemon` Extraction & Lean Wakeup Memory Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Extract Always-On Daemon out of `crates/pi-daemon` and `domains/coding/src/daemon_host` into a clean dual-subcrate top-level domain (`domains/daemon/kernel` + `domains/daemon`), decompose its 26K-line monoliths along the five Always-On primitives, and implement William Hu's Lean Wakeup filesystem memory (`instructions.md` + `index.md` + `notes/` + SQLite `reported`/`checkpoint_save`) with a default-on 24h idle Dreaming pass.

**Architecture:** Stage 1 performs a zero-behavior-change structural migration: `domains/daemon/kernel` (`pi-daemon-kernel`, zero `pi-coding` dependency) owns `storage/`, `inbox/`, `timers/`, `memory/`, `permissions/`, `outbox/`, and `runtime/`, while `domains/daemon` (`pi-daemon`) composes `pi-daemon-kernel` with `pi-coding` under `src/host/`, allowing `domains/coding` to drop `pi-daemon` completely. Stage 2 builds `<agent_dir>/daemon/home/{instructions.md, index.md, notes/}`, frozen prefix persona/instructions, per-wake bounded `index.md` + 48h `reported` + `checkpoint_save`, symlink-safe personal-note write exemptions + `instructions.md` tamper protection, and a budget-gated 24h idle Dreaming pass (`pi daemon dream`).

**Tech Stack:** Rust 2024 (`rust-version = "1.98"`), `pi-core`, `pi-plugin` (`features = ["channel"]`, ABI 45), `pi`, `pi-coding`, `pi-plugin-budget`, `rusqlite` `0.40.2` (`bundled`, WAL), `fs2`, `axum` `0.8`, `chrono` / `chrono-tz`, `tokio`, `serde` / `serde_json`.

**Spec:** `docs/superpowers/specs/2026-12-12-daemon-domain-and-memory-design.md`

## Global Constraints

- **Inward dependency boundaries (`crates/pi/tests/dependency_graph.rs`):** Zero `crates/*` packages may depend on `pi-daemon` or `pi-daemon-kernel`; `pi-daemon-kernel` (`version = "0.1.0"`) must have zero `pi-coding` / `pi-workspace` dependencies; `domains/coding` (`pi-coding`) must have zero `pi-daemon` / `pi-daemon-kernel` dependencies; `crates/pi-*` (ABI 45) and `domains/coding/settings` (`pi-settings`) remain untouched.
- **Two-stage lossless execution:** Tasks 1–2 (Stage 1 structural extraction & file decomposition) must pass 100% of existing daemon, coding, dependency-graph, and Feishu E2E tests with zero behavioral drift before Task 3 begins.
- **Module clarity:** Split every >1,500-line monolith along the five Always-On primitives (`storage/`, `inbox/`, `timers/`, `memory/`, `permissions/`, `outbox/`, `runtime/`, `host/`) and place unit tests in sibling `tests.rs` files; `pi-daemon-kernel` modules must never depend upward on `host/`.
- **Filesystem security & permissions:** `<agent_dir>/daemon/`, `daemon/home/`, and `daemon/home/notes/` enforce `0700` on Unix; `instructions.md`, `index.md`, and `notes/*.md` enforce `0600` on Unix; existing user-edited files are never overwritten; symlink escapes outside `daemon/home/` are rejected via canonical ancestor checks.
- **Exact memory & Dreaming constants:** `MAX_INDEX_MD_PROMPT_BYTES = 4_096`; `MAX_RECENT_NOTIFICATIONS_PROMPT_BYTES = 3_500` (`48h` window); `checkpoint_save` `summary` max `1_000` chars; `DreamingConfig` defaults: `enabled = true`, `interval_ms = 86_400_000` (`24h`), `min_idle_ms = 300_000` (`5m`), `stale_checkpoint_ttl_ms = 604_800_000` (`7d`), `max_transcript_excerpt_bytes = 24_576` (`24KB`), disk-poll throttle `60_000 ms`; Dreaming thread `ThreadKey::new("daemon:dream", "maintenance")` (`job_id = "__daemon_dream__"`) runs as a fresh single-turn session at `<sessions_dir>/dreaming.jsonl` excluded from `.thread.json`, `ListSessions`, `pi attach`, and Dreaming's own `.jsonl` scan.
- **GitNexus workflow (`AGENTS.md`):** Run `node .gitnexus/run.cjs impact "<symbol>" --direction upstream --repo .` before editing existing functions/methods (confirm `UNKNOWN` via text search, warn on `HIGH`/`CRITICAL`), and run `node .gitnexus/run.cjs detect-changes --scope all --repo .` before every `git commit`.

## Review Focus

1. **Symlink escape out of `<agent_dir>/daemon/home/notes/` (`notes/escape.md -> <readonly-repo>/src/lib.rs`):** Writing through a symlink or `..` inside `daemon/home/notes/` that resolves outside `daemon/home/notes/` must NOT inherit the personal-note write exemption and must be blocked by `read_only` / `confine_to_roots` confinement (tested in Task 5).
2. **Multi-byte CJK / emoji UTF-8 boundary truncation in `index.md` (> 4,096 bytes) and Dreaming `.jsonl` excerpts (> 24,576 bytes):** Truncating at byte `4_096` or `24_576` inside a 3-byte Chinese character or 4-byte emoji must step back to a valid UTF-8 `char` boundary without panicking and append the truncation notice cleanly (tested in Tasks 3 & 4).
3. **Background prompt-injection mutating `instructions.md` via `bash` or relative path (`echo ... >> instructions.md` when `cwd == daemon/home`):** Both structured file tools (`write`/`edit`/`hashline_edit`) and shell commands (`bash`/`powershell`) targeting `instructions.md` (by absolute path, `~/...`, or relative path from `daemon/home`) must be hard-denied on background wakes (`TimerWake`/`Alert`/Dreaming), and require per-call `ask` without `"Always allow"` rule persistence on direct `Prompt` turns (tested in Task 5).
4. **50ms `DaemonEngine` loop spin when Dreaming hits 100% `pi-plugin-budget` (`skipped_budget`):** When `pi-plugin-budget` aborts a Dreaming turn at 0 HTTP bytes (`StopReason::Aborted` with `"Budget limit reached"`), `dreaming_state` must record `last_status = "skipped_budget"` and `cooldown_until_ms = now_ms + interval_ms` while preserving `last_dream_at_ms` and `last_reviewed_mtime_ms` so the engine neither retries every 50ms nor marks unreviewed sessions as reviewed (tested in Task 6).
5. **Threat/brainworm sanitization on shared read-only `SOUL.md` / `USER.md` when `HermesMemoryPlugin` is disabled in Daemon sessions:** Invisible/bidirectional Unicode or prompt-injection markers inside `<agent_dir>/SOUL.md` or `<agent_dir>/pi-hermes-memory/USER.md` must be sanitized/blocked before entering the daemon's frozen prompt prefix (tested in Task 5).

---

## File Structure

- **Stage 1 — Domain Extraction & Monolith Decomposition:**
  - Create `domains/daemon/kernel/Cargo.toml` (`name = "pi-daemon-kernel"`, `version = "0.1.0"`, zero `pi-coding` deps) and decomposed modules under `domains/daemon/kernel/src/`:
    - `lib.rs`, `storage/{mod.rs, schema.rs, fs_guard.rs, tests.rs}`
    - `inbox/{mod.rs, pairing.rs, tests.rs}`
    - `timers/{mod.rs, tests.rs}`
    - `memory/{mod.rs, reported.rs, tests.rs}` (extracting `TaskCheckpoint` & 48h `notification_log` from `outbox.rs`)
    - `permissions/{mod.rs, shell_classifier.rs, policy.rs, service.rs, gate_plugin.rs, tests.rs}`
    - `outbox/{mod.rs, quiet_hours.rs, dispatcher.rs, tools.rs, tests.rs}`
    - `runtime/{mod.rs, supervisor.rs, webhook_channel.rs, tests.rs}` & `runtime/ipc/{mod.rs, protocol.rs, server.rs, client.rs, tests.rs}`
  - Create `domains/daemon/Cargo.toml` (`name = "pi-daemon"`, `version.workspace = true`), `domains/daemon/README.md`, `domains/daemon/plugins/.gitkeep`, and decomposed host modules under `domains/daemon/src/`:
    - `lib.rs` (`pub use pi_daemon_kernel::*;` + host exports)
    - `host/{mod.rs, host_impl.rs, timer_source.rs, tool_fence.rs, wakeup_prompt.rs, worktrees.rs, workspace_tool.rs}`
  - Move `domains/coding/tests/integration/daemon_sessions.rs` and the 2 daemon tests from `domains/coding/tests/integration/budget_gate.rs` into `domains/daemon/tests/daemon_sessions.rs` and `domains/daemon/tests/daemon_budget.rs`.
  - Remove `crates/pi-daemon/` and `domains/coding/src/daemon_host/`.
  - Modify `Cargo.toml`, `domains/coding/Cargo.toml`, `domains/coding/src/lib.rs`, `apps/pi-cli/Cargo.toml`, `apps/pi-cli/src/commands/daemon.rs`, `plugins/channels/pi-plugin-feishu/tests/feishu_mock_e2e.rs`, and `crates/pi/tests/dependency_graph.rs`.
- **Stage 2 — Lean Wakeup Memory & 24h Idle Dreaming:**
  - Create `domains/daemon/kernel/src/memory/home_layout.rs` — `DaemonHomeMemory`, `DaemonHomePathKind`, `0700`/`0600` templates, UTF-8-safe bounded `index.md` reader.
  - Create `domains/daemon/kernel/src/memory/checkpoint_tool.rs` — `CheckpointSaveTool` (`checkpoint_save`).
  - Create `domains/daemon/kernel/src/memory/dreaming.rs` — `DreamingConfig`, `DreamingState`, `DreamOutcomeStatus`, `DreamingScheduler`, stale checkpoint cleanup, UTF-8-safe `.jsonl` delta excerpt builder.
  - Modify `domains/daemon/kernel/src/storage/schema.rs` & `runtime/ipc/{protocol.rs, server.rs, client.rs}` — `dreaming_state` table, `IpcRequest::TriggerDream { force: bool }`, `DaemonDreamReport`, `DaemonStatusReport` dreaming fields.
  - Create `domains/daemon/src/host/persona.rs` & `domains/daemon/src/host/dreaming_runner.rs`; modify `domains/daemon/src/host/{mod.rs, tool_fence.rs, wakeup_prompt.rs, host_impl.rs}` and `domains/daemon/kernel/src/permissions/{policy.rs, shell_classifier.rs}`.
  - Modify `apps/pi-cli/src/cli/args.rs` & `apps/pi-cli/src/commands/daemon.rs` — `"daemon": { "dreaming": ... }` in `channels.json` + hot-reload + `pi daemon dream [--force]` + `pi daemon status` dreaming line.
  - Create `domains/daemon/tests/daemon_memory_and_dreaming.rs` and update `docs/architecture.md`.

---

### Task 1: Create `domains/daemon/kernel` (`pi-daemon-kernel`) & Decompose Kernel Monoliths

**Files:**
- Create: `domains/daemon/kernel/Cargo.toml`
- Create: `domains/daemon/kernel/src/lib.rs`
- Create: `domains/daemon/kernel/src/storage/{mod.rs, schema.rs, fs_guard.rs, tests.rs}`
- Create: `domains/daemon/kernel/src/inbox/{mod.rs, pairing.rs, tests.rs}`
- Create: `domains/daemon/kernel/src/timers/{mod.rs, tests.rs}`
- Create: `domains/daemon/kernel/src/memory/{mod.rs, reported.rs, tests.rs}`
- Create: `domains/daemon/kernel/src/permissions/{mod.rs, shell_classifier.rs, policy.rs, service.rs, gate_plugin.rs, tests.rs}`
- Create: `domains/daemon/kernel/src/outbox/{mod.rs, quiet_hours.rs, dispatcher.rs, tools.rs, tests.rs}`
- Create: `domains/daemon/kernel/src/runtime/{mod.rs, supervisor.rs, webhook_channel.rs, tests.rs}`
- Create: `domains/daemon/kernel/src/runtime/ipc/{mod.rs, protocol.rs, server.rs, client.rs, tests.rs}`
- Modify: `Cargo.toml` (register `"domains/daemon/kernel"` workspace member and `pi-daemon-kernel = { path = "domains/daemon/kernel" }`)

**Interfaces:**
- Consumes: `pi-core`, `pi-plugin` (`features = ["channel"]`), `pi-utils`, `rusqlite`, `fs2`, `axum`, `chrono`, `chrono-tz`, `sha2`, `tokio`, `uuid`.
- Produces: Every public type, constant, function, and module path currently exported by `crates/pi-daemon/src/lib.rs` (`DaemonError`, `DaemonStore`, `PrivateDaemonDir`, `DurableInbox`, `PairingService`, `AccessProfile`, `GlobalTimerTicker`, `DueTimerSource`, `DurableOutbox`, `TaskCheckpoint`, `UnattendedPolicy`, `ApprovalService`, `ApprovalGatePlugin`, `DaemonEngine`, `DaemonSessionHost`, `ipc::*`, etc.) re-exported identically from `pi_daemon_kernel`.

- [ ] **Step 1: Run GitNexus impact check on `crates/pi-daemon` entry points**

Run:
```bash
node .gitnexus/run.cjs impact "DaemonEngine" --direction upstream --repo .
node .gitnexus/run.cjs impact "DurableOutbox" --direction upstream --repo .
```

- [ ] **Step 2: Create `domains/daemon/kernel/Cargo.toml` (`version = "0.1.0"`, zero `pi-coding` deps) and add it to workspace `Cargo.toml`**

Verify that `packages/pi/test/release.test.ts` expectations remain intact because `pi-daemon-kernel` uses `version = "0.1.0"` (matching `pi-workspace` and `pi-tool-support`).

- [ ] **Step 3: Decompose `crates/pi-daemon/src/*.rs` into the 7 primitive subdirectories under `domains/daemon/kernel/src/`**

Split each >1,500-line file by responsibility while preserving 100% of existing public signatures and moving `#[cfg(test)]` blocks into sibling `tests.rs` files:
- `permissions.rs` (3,016 lines) -> `permissions/{mod.rs, shell_classifier.rs, policy.rs, tests.rs}`
- `approval_gate.rs` (3,579 lines) -> `permissions/{service.rs, gate_plugin.rs}` (+ tests in `permissions/tests.rs`)
- `outbox.rs` (2,952 lines) + `tools.rs` (1,358 lines) -> `memory/reported.rs` (`TaskCheckpoint`, `NOTIFICATION_LEDGER_WINDOW_MS`, `MAX_RECENT_NOTIFICATIONS_PROMPT_BYTES`, `save_task_checkpoint` / `load_task_checkpoint` / `recent_notifications_prompt` delegated from `DurableOutbox` for backward compatibility) + `outbox/{mod.rs, quiet_hours.rs, dispatcher.rs, tools.rs, tests.rs}`
- `ipc.rs` (3,161 lines) -> `runtime/ipc/{mod.rs, protocol.rs, server.rs, client.rs, tests.rs}`
- `store.rs` + `fs_guard.rs` -> `storage/{mod.rs, schema.rs, fs_guard.rs, tests.rs}`
- `inbox.rs` + `pairing.rs` -> `inbox/{mod.rs, pairing.rs, tests.rs}`
- `timers.rs` -> `timers/{mod.rs, tests.rs}`
- `engine.rs` + `supervisor.rs` + `webhook_channel.rs` -> `runtime/{mod.rs, supervisor.rs, webhook_channel.rs, tests.rs}`
Keep compatibility module aliases (`pub use runtime::ipc;`, etc.) in `domains/daemon/kernel/src/lib.rs` so callers using `pi_daemon::ipc::*` compile unchanged.

- [ ] **Step 4: Run all migrated kernel unit tests and Clippy**

Run:
```bash
cargo test -p pi-daemon-kernel
cargo clippy -p pi-daemon-kernel --all-targets -- -D warnings
```
Expected: ALL unit tests pass with zero warnings, and no production `.rs` file in `domains/daemon/kernel/src/` exceeds 1,200 lines.

- [ ] **Step 5: Check graph changes and commit**

```bash
node .gitnexus/run.cjs detect-changes --scope all --repo .
git add Cargo.toml Cargo.lock domains/daemon/kernel
git commit -m "refactor(daemon): create domains/daemon/kernel decomposed by Always-On primitives"
```

---

### Task 2: Create `domains/daemon` (`pi-daemon`), Decouple `domains/coding`, Remove `crates/pi-daemon`, and Enforce Dependency Boundaries

**Files:**
- Create: `domains/daemon/Cargo.toml`
- Create: `domains/daemon/README.md`
- Create: `domains/daemon/plugins/.gitkeep`
- Create: `domains/daemon/src/lib.rs`
- Create: `domains/daemon/src/host/{mod.rs, host_impl.rs, timer_source.rs, tool_fence.rs, wakeup_prompt.rs, worktrees.rs, workspace_tool.rs}`
- Create: `domains/daemon/tests/daemon_sessions.rs`
- Create: `domains/daemon/tests/daemon_budget.rs`
- Delete: `crates/pi-daemon/`
- Delete: `domains/coding/src/daemon_host/`
- Delete: `domains/coding/tests/integration/daemon_sessions.rs`
- Modify: `Cargo.toml`
- Modify: `domains/coding/Cargo.toml`
- Modify: `domains/coding/src/lib.rs`
- Modify: `domains/coding/tests/integration/main.rs`
- Modify: `domains/coding/tests/integration/budget_gate.rs`
- Modify: `apps/pi-cli/src/commands/daemon.rs`
- Modify: `plugins/channels/pi-plugin-feishu/tests/feishu_mock_e2e.rs`
- Modify: `crates/pi/tests/dependency_graph.rs`

**Interfaces:**
- Consumes: `pi-daemon-kernel` from Task 1; `pi`, `pi-coding`, `pi-plugin-budget`, `pi-plugin-schedule`, `pi-plugin-workspace`, `pi-workspace`, `pi-settings`.
- Produces:
  - `pi_daemon` re-exporting `pi_daemon_kernel::*` plus `DaemonSessionRunner` (`pub type CodingDaemonSessionRunner = DaemonSessionRunner;`), `CodingTimerSource`, `ActiveDaemonSessionInfo`, `DEFAULT_DAEMON_SESSION_IDLE_TTL`, `DaemonClaimOutcome`, `ManagedWorktree`, `ManagedWorktreeService`, `WORKSPACE_ENTER_TOOL_NAME`, `WorkspaceEnterMode`, `WorkspaceEnterTool`.
  - `pi_coding` completely free of `pi-daemon` / `pi-daemon-kernel` dependencies.
  - `crates/pi/tests/dependency_graph.rs` enforcing that `crates/*` never depends on `pi-daemon` or `pi-daemon-kernel`, and `pi-daemon-kernel` never depends on `pi-coding` or `pi-workspace`.

- [ ] **Step 1: Run GitNexus impact check on `CodingDaemonSessionRunner` and `expand_tilde_path`**

Run:
```bash
node .gitnexus/run.cjs impact "CodingDaemonSessionRunner" --direction upstream --repo .
rg -n "CodingDaemonSessionRunner|CodingTimerSource|ManagedWorktreeService" crates/ domains/ apps/ plugins/
```

- [ ] **Step 2: Write failing dependency-boundary assertions in `crates/pi/tests/dependency_graph.rs`**

Extend `crates/pi/tests/dependency_graph.rs` so:
1. `DOMAIN_PRODUCTS` includes `"pi-coding"`, `"pi-coding-eval"`, `"pi-daemon"`, and `"pi-daemon-kernel"` (no `crates/*` package may depend on any of them, even in `dev-dependencies`);
2. A new test `daemon_kernel_and_coding_remain_decoupled` asserts that `pi-daemon-kernel` has zero direct/transitive normal dependencies on `pi-coding` or `pi-workspace`, and `pi-coding` has zero direct/transitive dependencies on `pi-daemon` or `pi-daemon-kernel`.

Run: `cargo test -p pi --test dependency_graph`
Expected: FAIL (because `crates/pi-daemon` still lives under `crates/` and `pi-coding` still depends on `pi-daemon`).

- [ ] **Step 3: Move `crates/pi-daemon` -> `domains/daemon`, decompose `daemon_host` into `domains/daemon/src/host/`, and decouple `domains/coding`**

1. Export `pub use host::expand_tilde_path;` in `domains/coding/src/lib.rs` (if needed by `host/`), remove `mod daemon_host;` and its re-exports from `domains/coding/src/lib.rs`, and remove `pi-daemon.workspace = true` from `domains/coding/Cargo.toml`.
2. Split `domains/coding/src/daemon_host/mod.rs` (2,442 lines) into focused modules under `domains/daemon/src/host/`:
   - `timer_source.rs` (`CodingTimerSource`)
   - `tool_fence.rs` (`PathArgMode`, `check_daemon_tool_confinement`, `DaemonBoundTool`, `DaemonDynamicScheduleTool`)
   - `wakeup_prompt.rs` (`DaemonSessionPlugin`, `DaemonLiveApprovalGatePlugin`)
   - `worktrees.rs` (`ManagedWorktree`, `ManagedWorktreeService`)
   - `workspace_tool.rs` (`WorkspaceEnterMode`, `WorkspaceEnterTool`)
   - `host_impl.rs` (`DaemonSessionHost` implementation & live event forwarder)
   - `mod.rs` (`DaemonSessionRunner` + `pub type CodingDaemonSessionRunner = DaemonSessionRunner;`)
3. Update root `Cargo.toml` (`"domains/daemon"` replacing `"crates/pi-daemon"`, `pi-daemon = { path = "domains/daemon" }`) and delete `crates/pi-daemon/`.
4. Update imports in `apps/pi-cli/src/commands/daemon.rs` and `plugins/channels/pi-plugin-feishu/tests/feishu_mock_e2e.rs` from `pi_coding::CodingDaemonSessionRunner` to `pi_daemon::DaemonSessionRunner` (or `pi_daemon::CodingDaemonSessionRunner`), and move `daemon_sessions.rs` + the 2 daemon tests from `budget_gate.rs` into `domains/daemon/tests/`.

- [ ] **Step 4: Run Stage 1 parity verification across all affected crates and Node release test**

Run:
```bash
cargo test -p pi --test dependency_graph
cargo test -p pi-daemon-kernel
cargo test -p pi-daemon
cargo test -p pi-coding --lib
cargo test -p pi-coding --test integration budget_gate
cargo test -p pi-plugin-feishu
cargo check -p pi-cli --all-targets
cargo clippy -p pi-daemon-kernel -p pi-daemon -p pi-coding -p pi-cli --all-targets -- -D warnings
```
Expected: ALL PASS with zero warnings — Stage 1 refactoring is 100% behavior-preserving.

- [ ] **Step 5: Check graph changes and commit Stage 1**

```bash
node .gitnexus/run.cjs detect-changes --scope all --repo .
git add -A
git commit -m "refactor(domains): extract standalone domains/daemon and decouple domains/coding"
```

---

### Task 3: `DaemonHomeMemory` (`instructions.md`, `index.md`, `notes/`) & `checkpoint_save` Tool in `pi-daemon-kernel`

**Files:**
- Create: `domains/daemon/kernel/src/memory/home_layout.rs`
- Create: `domains/daemon/kernel/src/memory/checkpoint_tool.rs`
- Modify: `domains/daemon/kernel/src/memory/mod.rs`
- Modify: `domains/daemon/kernel/src/memory/tests.rs`

**Interfaces:**
- Consumes: `DaemonStore`, `DurableOutbox`, `TaskCheckpoint`, `RunOutboxContext`, `PrivateDaemonDir` in `pi-daemon-kernel`.
- Produces:
  - `pub const MAX_INDEX_MD_PROMPT_BYTES: usize = 4_096;`
  - `pub const CHECKPOINT_SAVE_TOOL_NAME: &str = "checkpoint_save";`
  - `#[derive(Debug, Clone, Copy, PartialEq, Eq)] pub enum DaemonHomePathKind { Instructions, PersonalNotes, OtherHome, Outside }`
  - `#[derive(Debug, Clone)] pub struct DaemonHomeMemory`:
    - `pub fn open_and_initialize(daemon_dir: &PrivateDaemonDir) -> Result<Self, DaemonError>` (creates `0700` `home/` and `home/notes/`, writes `0600` default `instructions.md` and `index.md` **only if absent**)
    - `pub fn home_dir(&self) -> &Path`, `pub fn instructions_path(&self) -> PathBuf`, `pub fn index_path(&self) -> PathBuf`, `pub fn notes_dir(&self) -> PathBuf`
    - `pub fn read_instructions_prefix(&self) -> Result<Option<String>, DaemonError>`
    - `pub fn render_wakeup_index_section(&self) -> Result<String, DaemonError>` (UTF-8-safe truncation at `MAX_INDEX_MD_PROMPT_BYTES` + `notes/` absolute path guidance)
    - `pub fn classify_candidate_path(&self, base_cwd: &Path, raw_path: &str) -> DaemonHomePathKind` (resolving `~`, relative paths against `base_cwd`, and `canonicalize` on the deepest existing ancestor so symlinks inside `notes/` pointing outside `notes/` return `DaemonHomePathKind::Outside`!)
  - `pub struct CheckpointSaveTool::new(outbox: DurableOutbox) -> Self` implementing `pi_plugin::Tool` (`action: "set" | "clear"`, `summary: Option<String>` max 1,000 Unicode chars, `waiting_for: Option<String>`, `scope: "current" | "global"` reading active workspace from `RunOutboxContext` on `ToolContext::env()`).

- [ ] **Step 1: Write failing unit tests in `domains/daemon/kernel/src/memory/tests.rs`**

Cover:
1. `home_memory_initializes_0700_0600_skeleton_and_never_overwrites_user_edits`
2. `index_md_wakeup_section_truncates_safely_on_multibyte_cjk_and_emoji_boundaries` (construct >4,096 bytes where byte index `4_096` lands mid-Chinese char `'记'` and mid-emoji `'🧠'`, verify no panic, valid UTF-8, and truncation hint present)
3. `classify_candidate_path_detects_instructions_allows_notes_and_rejects_symlink_escape_outside_notes` (create symlink `notes/escape.md -> outside_dir/secret.rs`, verify `classify_candidate_path` returns `DaemonHomePathKind::Outside`)
4. `checkpoint_save_tool_sets_updates_and_clears_workspace_and_global_checkpoints` (including rejecting `summary` > 1,000 chars and empty `summary` on `"set"`).

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test -p pi-daemon-kernel memory::tests`
Expected: FAIL.

- [ ] **Step 3: Implement `home_layout.rs` and `checkpoint_tool.rs` and export from `pi-daemon-kernel`**

Ensure `open_and_initialize` rejects symlinks on `home/`, `notes/`, `instructions.md`, and `index.md`, creates new files with `OpenOptionsExt::mode(0o600)` on Unix, and `truncate_utf8_at_char_boundary(s, MAX_INDEX_MD_PROMPT_BYTES)` steps backward while `!s.is_char_boundary(end)`.

- [ ] **Step 4: Run tests and Clippy to verify they pass**

Run:
```bash
cargo test -p pi-daemon-kernel memory::tests
cargo clippy -p pi-daemon-kernel --all-targets -- -D warnings
```
Expected: PASS with zero warnings.

- [ ] **Step 5: Check graph changes and commit**

```bash
node .gitnexus/run.cjs detect-changes --scope all --repo .
git add domains/daemon/kernel
git commit -m "feat(daemon-kernel): add DaemonHomeMemory skeleton, UTF-8 index reader, and checkpoint_save tool"
```

---

### Task 4: `DreamingConfig`, `dreaming_state` Schema, 0-Token `DreamingScheduler`, `.jsonl` Delta Excerpt Builder & IPC Protocol

**Files:**
- Create: `domains/daemon/kernel/src/memory/dreaming.rs`
- Modify: `domains/daemon/kernel/src/storage/schema.rs`
- Modify: `domains/daemon/kernel/src/memory/mod.rs`
- Modify: `domains/daemon/kernel/src/memory/tests.rs`
- Modify: `domains/daemon/kernel/src/runtime/ipc/{protocol.rs, server.rs, client.rs, tests.rs}`

**Interfaces:**
- Consumes: `DaemonStore`, `DurableInbox`, `ApprovalService` in `pi-daemon-kernel`.
- Produces:
  - `pub const DREAM_THREAD_CHANNEL: &str = "daemon:dream";`
  - `pub const DREAM_THREAD_CONVERSATION: &str = "maintenance";`
  - `pub const DREAM_JOB_ID: &str = "__daemon_dream__";`
  - `pub const DREAM_SESSION_FILENAME: &str = "dreaming.jsonl";`
  - `pub fn dream_thread_key() -> ThreadKey` and `pub fn is_dream_thread(thread: &ThreadKey) -> bool`
  - `#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)] #[serde(rename_all = "camelCase", deny_unknown_fields)] pub struct DreamingConfig { pub enabled: bool, pub interval_ms: i64, pub min_idle_ms: i64, pub stale_checkpoint_ttl_ms: i64, pub max_transcript_excerpt_bytes: usize }` (with `#[serde(default)]` fields matching exact Spec §5.3.2 defaults)
  - `#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)] pub struct DreamingState { pub last_dream_at_ms: i64, pub cooldown_until_ms: i64, pub last_dream_session_id: Option<String>, pub last_reviewed_mtime_ms: i64, pub last_status: String, pub last_summary: Option<String> }`
  - `#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)] #[serde(rename_all = "snake_case")] pub enum DreamOutcomeStatus { Completed, SkippedNoActivity, SkippedBudget, Failed }`
  - `pub struct TranscriptDelta { pub max_mtime_ms: i64, pub session_count: usize, pub excerpt: String }`
  - `pub fn collect_incremental_transcripts(sessions_dir: &Path, since_mtime_ms: i64, max_bytes: usize) -> Result<Option<TranscriptDelta>, DaemonError>` (ignores `dreaming.jsonl` and files with 0 user/assistant message entries; UTF-8-safe truncation at `max_bytes`)
  - `pub struct DreamingScheduler` (`load_state`, `record_completed`, `record_skipped_budget`, `record_failed`, `prune_stale_checkpoints`, `poll_automatic_due(now_ms, active_runs, last_ordinary_activity_ms) -> Result<bool, DaemonError>` with `60_000 ms` in-memory scan throttle)
  - `IpcRequest::TriggerDream { #[serde(default)] force: bool }`, `IpcResponse::DreamReport(DaemonDreamReport)`, and optional `dreaming: Option<DreamingState>` on `DaemonStatusReport`.

- [ ] **Step 1: Write failing unit tests in `domains/daemon/kernel/src/memory/tests.rs` and `runtime/ipc/tests.rs`**

Cover:
1. `dreaming_scheduler_skips_with_zero_work_when_no_new_sessions_and_preserves_last_dream_at_ms` (verify `60s` throttle, `last_dream_at_ms` unchanged on no-activity skip, and immediate trigger once a new `.jsonl` appears and `min_idle_ms` elapses)
2. `dreaming_scheduler_skipped_budget_sets_24h_cooldown_without_advancing_reviewed_mtime`
3. `collect_incremental_transcripts_excludes_dreaming_jsonl_empty_headers_and_truncates_utf8_safely` (test `24_576`-byte boundary landing inside multi-byte CJK text)
4. `prune_stale_checkpoints_removes_entries_older_than_7d_unless_workspace_has_pending_approval`
5. `ipc_trigger_dream_and_status_dreaming_state_roundtrip`.

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test -p pi-daemon-kernel`
Expected: FAIL.

- [ ] **Step 3: Implement `dreaming_state` DDL in `storage/schema.rs`, `memory/dreaming.rs`, and IPC DTO extensions**

Ensure `SCHEMA_VERSION` / idempotent `CREATE TABLE IF NOT EXISTS dreaming_state` upgrades existing `state.db` files seamlessly without breaking existing stores.

- [ ] **Step 4: Run tests and Clippy to verify they pass**

Run:
```bash
cargo test -p pi-daemon-kernel
cargo clippy -p pi-daemon-kernel --all-targets -- -D warnings
```
Expected: PASS with zero warnings.

- [ ] **Step 5: Check graph changes and commit**

```bash
node .gitnexus/run.cjs detect-changes --scope all --repo .
git add domains/daemon/kernel
git commit -m "feat(daemon-kernel): add DreamingScheduler, dreaming_state schema, transcript delta collector, and dream IPC"
```

---

### Task 5: Host Lean-Wakeup Prompt Assembly, Sanitized `SOUL.md`/`USER.md`, Personal-Note Fence Exemption & `instructions.md` Guard

**Files:**
- Create: `domains/daemon/src/host/persona.rs`
- Modify: `domains/daemon/kernel/src/permissions/{policy.rs, shell_classifier.rs, mod.rs, tests.rs}`
- Modify: `domains/daemon/src/host/{mod.rs, tool_fence.rs, wakeup_prompt.rs}`

**Interfaces:**
- Consumes: `DaemonHomeMemory`, `DaemonHomePathKind`, `CheckpointSaveTool`, `CHECKPOINT_SAVE_TOOL_NAME` from Task 3.
- Produces:
  - `persona::load_frozen_daemon_prefix(agent_dir: &Path, home_memory: &DaemonHomeMemory) -> Vec<String>` (loads `<agent_dir>/SOUL.md` -> `<agent_dir>/pi-hermes-memory/SOUL.md`, `<agent_dir>/pi-hermes-memory/USER.md`, and `<agent_dir>/daemon/home/instructions.md`; scans each block for invisible/bidi Unicode carriers and prompt-injection patterns, replacing risky entries with `[BLOCKED: ...]` markers; injected into `owner_config.append_system_prompts` while forcing `owner_config.features.memory = false` so `HermesMemoryPlugin` is never registered in Daemon sessions).
  - `UnattendedPolicy::with_daemon_home(mut self, home: DaemonHomeMemory) -> Self`:
    - Top-tier constitutional rule: if tool or `bash`/`powershell` command mutates/targets `instructions.md`, `is_background_wake == true` -> `PolicyDecision::Deny`; `is_background_wake == false` -> behaves as built-in high-risk target (`ask` in `Default`/`AcceptEdits`/`Auto`, `Deny` in `Plan`/`DontAsk`, `Allow` only in explicit `Bypass`, and `suggest_allow_rule` returns `None` so `"Always allow"` is never persisted for `instructions.md`).
    - Personal-note exemption: structured file operations on `DaemonHomePathKind::PersonalNotes` (`index.md`, `notes/**`) bypass `tool_fence.rs` `read_only` / `isolated_worktree` confinement and auto-allow in `UnattendedPolicy` (after checking explicit user `permissions.deny`/`permissions.ask` and `OwnerPermissionMode::Plan`).
  - `DaemonSessionPlugin` (`wakeup_prompt.rs`) registers `CheckpointSaveTool` and injects `home_memory.render_wakeup_index_section()` + 48h `reported` + `TaskCheckpoint` in `before_agent_start`.

- [ ] **Step 1: Run GitNexus impact check on `UnattendedPolicy::evaluate` and `suggest_allow_rule`**

Run:
```bash
node .gitnexus/run.cjs impact "UnattendedPolicy" --direction upstream --repo .
node .gitnexus/run.cjs impact "suggest_allow_rule" --direction upstream --repo .
```

- [ ] **Step 2: Write failing unit & host tests in `permissions/tests.rs` and `domains/daemon/src/host/`**

Cover:
1. `background_wake_hard_denies_file_tools_and_bash_targeting_instructions_md_including_relative_cwd`
2. `conversational_prompt_asks_for_instructions_md_without_offering_always_allow_rule`
3. `personal_notes_allow_writes_inside_readonly_repo_while_blocking_symlink_escape_and_plan_mode`
4. `daemon_prefix_loads_readonly_soul_user_and_instructions_blocks_brainworms_and_disables_hermes_tools`.

- [ ] **Step 3: Run tests to verify they fail**

Run: `cargo test -p pi-daemon-kernel permissions::tests && cargo test -p pi-daemon`
Expected: FAIL.

- [ ] **Step 4: Implement `persona.rs`, `UnattendedPolicy` / `shell_classifier` `instructions.md` & `PersonalNotes` rules, `tool_fence.rs` exemption, and `wakeup_prompt.rs` wiring**

Ensure `CheckpointSaveTool` is wrapped in `DaemonBoundTool` so it receives the live `RunOutboxContext` (active workspace name and `now_ms`) on every call, and include `"checkpoint_save"` in `UnattendedPolicy` built-in readonly/safe tools.

- [ ] **Step 5: Run tests and Clippy to verify they pass**

Run:
```bash
cargo test -p pi-daemon-kernel
cargo test -p pi-daemon
cargo clippy -p pi-daemon-kernel -p pi-daemon --all-targets -- -D warnings
```
Expected: PASS with zero warnings.

- [ ] **Step 6: Check graph changes and commit**

```bash
node .gitnexus/run.cjs detect-changes --scope all --repo .
git add domains/daemon
git commit -m "feat(daemon): wire Lean Wakeup prefix/index/checkpoint prompt, notes fence exemption, and instructions guard"
```

---

### Task 6: `DreamingRunner`, `DaemonEngine` Idle Hook, `pi daemon dream [--force]` CLI & Hot-Reload, E2E Suite, and Docs

**Files:**
- Create: `domains/daemon/src/host/dreaming_runner.rs`
- Create: `domains/daemon/tests/daemon_memory_and_dreaming.rs`
- Modify: `domains/daemon/kernel/src/runtime/mod.rs`
- Modify: `domains/daemon/kernel/src/runtime/ipc/server.rs`
- Modify: `domains/daemon/src/host/{mod.rs, host_impl.rs}`
- Modify: `apps/pi-cli/src/cli/args.rs`
- Modify: `apps/pi-cli/src/commands/daemon.rs`
- Modify: `domains/daemon/README.md`
- Modify: `docs/architecture.md`

**Interfaces:**
- Consumes: `DreamingConfig`, `DreamingState`, `DreamingScheduler`, `DreamOutcomeStatus`, `DaemonDreamReport`, `IpcRequest::TriggerDream`, `collect_incremental_transcripts`, `is_dream_thread` from Task 4; `DaemonHomeMemory`, `DaemonSessionRunner` from Tasks 3 & 5.
- Produces:
  - `DaemonSessionHost::run_dream(&self, force: bool, now_ms: i64) -> Result<DaemonDreamReport, DaemonError>` and `DaemonSessionHost::dreaming_state(&self) -> Result<Option<DreamingState>, DaemonError>` (default trait methods overridden on `DaemonSessionRunner`).
  - `DaemonEngine` periodic idle check calling `DreamingScheduler` / `host.run_dream(false, now_ms)` when idle (`active_runs == 0`, empty inbox, `now_ms - last_activity >= min_idle_ms`) and handling `IpcRequest::TriggerDream { force }`.
  - `<agent_dir>/channels.json` `"daemon": { "permissionMode": ..., "dreaming": { ... } }` hot-reloaded on `pi daemon reload` via `Arc<RwLock<DreamingConfig>>`.
  - CLI `pi daemon dream [--force]` and Dreaming summary line in `pi daemon status`.

- [ ] **Step 1: Run GitNexus impact check on `DaemonCommand` and `DaemonSectionConfig` in `apps/pi-cli`**

Run:
```bash
node .gitnexus/run.cjs impact "DaemonSectionConfig" --direction upstream --repo .
rg -n "DaemonCommand|DaemonSectionConfig" apps/pi-cli/src
```

- [ ] **Step 2: Write failing end-to-end integration tests in `domains/daemon/tests/daemon_memory_and_dreaming.rs`**

Cover 5 full end-to-end scenarios against a deterministic mock OpenAI SSE server:
1. `lean_wakeup_injects_frozen_instructions_bounded_index_and_allows_writing_notes_from_readonly_repo`: session enters a git repo in `read_only` mode -> modifying `repo/src/lib.rs` is blocked, while writing `<agent_dir>/daemon/home/notes/rca.md` and updating `index.md` succeeds without approval, and subsequent wake sees updated `index.md` in `before_agent_start`.
2. `checkpoint_save_persists_across_idle_eviction_and_surfaces_on_followup_wake`: Wake 1 calls `checkpoint_save` (`summary = "CI triggered on PR #42"`, `waiting_for = "green build"`), session is evicted from RAM (`evict_idle_sessions`), Wake 2 prompt contains the exact checkpoint summary and `waiting_for`.
3. `idle_dreaming_skips_with_zero_llm_calls_when_no_new_sessions_and_consolidates_notes_when_active`: 24h idle check with 0 sessions makes 0 HTTP requests; after 2 short daemon wakes complete, Dreaming runs a fresh single-turn session on `dreaming.jsonl` (excluded from `list_sessions()`), prunes >7d stale checkpoints, updates `notes/` + `index.md`, emits 0 Outbox notifications, and updates `dreaming_state` to `"completed"`.
4. `budget_exhausted_dreaming_aborts_at_zero_http_requests_and_sets_24h_cooldown_without_looping`: with `<agent_dir>/budget.json` exhausted (`$0.00` cap), Dreaming records `last_status = "skipped_budget"` and `cooldown_until_ms = now_ms + 86_400_000`, preserves `last_reviewed_mtime_ms`, and a second idle poll 100ms later makes 0 attempts.
5. `ipc_trigger_dream_and_channels_json_dreaming_config_hot_reload`: test `IpcRequest::TriggerDream { force: false }` (`skipped_no_activity` when clean) vs `{ force: true }` (`completed`), and `DaemonSectionConfig` deserializing `"dreaming"` with hot-reload update.

- [ ] **Step 3: Run E2E tests to verify they fail**

Run: `cargo test -p pi-daemon --test daemon_memory_and_dreaming`
Expected: FAIL.

- [ ] **Step 4: Implement `dreaming_runner.rs`, `DaemonEngine` idle Dreaming & `TriggerDream` IPC, `apps/pi-cli` `pi daemon dream [--force]` & `channels.json` hot-reload, and update `docs/architecture.md` + `domains/daemon/README.md`**

Key details in `dreaming_runner.rs`:
- Truncate/remove any previous `<sessions_dir>/dreaming.jsonl` before creating the fresh single-turn session so old Dreaming turns never accumulate in history; never write a `.thread.json` binding for `daemon:dream`, and filter `dreaming.jsonl` out of `collect_known_sessions` (`ListSessions` / `pi attach`).
- Inspect the single turn's `PromptOutcome`: if `StopReason::Aborted` with `error_message` containing `"Budget limit reached"`, call `scheduler.record_skipped_budget(now_ms)` (preserving `last_dream_at_ms` and `last_reviewed_mtime_ms`); otherwise on normal completion call `scheduler.record_completed(now_ms, &session_id, delta.max_mtime_ms, summary)`.

- [ ] **Step 5: Run full validation gates (`AGENTS.md` + Node release check)**

Run:
```bash
cargo test -p pi --test dependency_graph
cargo test -p pi-daemon-kernel
cargo test -p pi-daemon
cargo test -p pi-coding --lib
cargo test -p pi-coding --test integration budget_gate
cargo test -p pi-plugin-feishu
cargo test -p pi-cli --lib
cargo clippy -p pi-daemon-kernel -p pi-daemon -p pi-coding -p pi-cli -p pi-plugin-feishu --all-targets -- -D warnings
cargo fmt --all -- --check
git diff --check
```
If `packages/pi` has Node available, also run `node --test packages/pi/test/release.test.ts` (or `npm --prefix packages/pi test`).
Expected: ALL PASS with zero warnings.

- [ ] **Step 6: Check graph changes and commit**

```bash
node .gitnexus/run.cjs detect-changes --scope all --repo .
git add domains/daemon apps/pi-cli docs/architecture.md
git commit -m "feat(daemon,cli): add 24h idle Dreaming pass, pi daemon dream CLI, and architecture docs"
```
