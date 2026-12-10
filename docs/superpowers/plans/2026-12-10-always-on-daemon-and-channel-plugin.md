# Always-On Daemon & ChannelPlugin System (Phase 1) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Build `pi-rs`'s single-owner 0-token sleeping `pi-daemon`, the five Always-On primitives (Durable Inbox, Dual-Mode Timers, Worktree/Anti-Nag Memory, 0-Token Deferred Permissions, Durable Outbox), the `ChannelPlugin` / `ChannelPluginDriver` SDK (ABI v45), and the lightweight `pi attach` console with local `--resume` takeover.

**Architecture:** `crates/pi-plugin` (opt-in `feature = "channel"`, zero network I/O dependencies) defines `ChannelPlugin` and `ChannelPluginDriver`, extended across `crates/pi-plugin-macros` and `crates/pi-plugin-manager` as `NativePluginKind::Channel = 3`. `crates/pi-daemon` owns the domain-neutral SQLite WAL state engine (`Inbox`, `Outbox`, `ApprovalGatePlugin`, pairing, `daemon.sock` IPC, and built-in `local-webhook` reference channel); `domains/coding` wires lazy Git Worktree promotion (`workspace_enter`), Guest Oncall restricted generations, global `pi-plugin-schedule` ticking with bounded `follow_up` alarms, and native-only JS extension fallback; `apps/pi-cli` adds `pi daemon`, `pi approve`/`reject`, and `pi attach`.

**Tech Stack:** Rust 1.98 (Edition 2024), Tokio, `rusqlite` (bundled WAL), `fs2` OS locks, `axum` (loopback reference webhook), Ratatui (`pi attach` view), Serde/Schemars, Pi v4 JSONL sessions.

**Spec:** [Always-On Personal Agent & ChannelPlugin Design (Phase 1)](../specs/2026-12-10-always-on-daemon-and-channel-plugin-design.md)

## Global Constraints

- Dependencies point inward: `crates/pi-plugin` (`feature = "channel"`) must have zero HTTP, WebSocket, SQLite, or vendor SDK dependencies; `crates/pi-daemon` must not depend on `domains/coding`.
- Generation reload is atomic: `ChannelPluginDriver` prepares and validates the entire next generation (rejecting invalid options or duplicate `channel_id`s) before cancelling and draining previous connections; failed reloads leave active connections untouched.
- State directory `<agent_dir>/daemon/` must enforce `0700` directory and `0600` file/socket permissions on Unix, rejecting symlinks, home/root directories, or group/world-writable paths.
- Every deferred tool call in an unattended run must persist a matching `ToolResultMessage` in Pi v4 JSONL before stopping (`ToolCallBlock { reason, terminate: true }`)—never emit a dangling tool call or spin an extra LLM turn while awaiting approval.
- Unattended mutating runs must never modify the engineer's primary repository working tree (all background code edits happen inside `<agent_dir>/daemon/worktrees/<workspace>/<session-short-id>` with `confine_to_roots = true`), and `pi-daemon` runs native-Rust-only (`idle_ttl = 300s`, `max_concurrent_runs = 4`, `min_followup_delay = 30s`, `max_chain_depth = 8`).
- Before editing any existing symbol, run `node .gitnexus/run.cjs impact "<symbol>" --direction upstream --repo .`, report callers/processes/risk, warn on HIGH/CRITICAL, and verify UNKNOWN via text search. Preserve all unrelated staged/unstaged worktree changes; commit only when explicitly requested by the user after `node .gitnexus/run.cjs detect-changes --scope all --repo .` and validation gates pass.

## Review Focus

- Spoofed `sender.is_verified_owner = true` or non-owner `@` mention from an unallowlisted group chat must be overridden/dropped by `DurableInbox` admission using `state.db` `owner_pairings` and `oncall_groups` before any session boots (Task 2 & Task 6).
- Parallel tool batch mixing a fast `Allow` read call with a `DeferForApproval` write call must patch every sibling result in that batch to `terminate: Some(true)` so `pi-agent` stops immediately without firing one wasted post-deferral LLM turn (Task 5).
- Post-approval replay where the model alters tool arguments (e.g. changing `git push origin pi/fix` to `git push --force`) must fail the `(tool_name, canonical_args_hash)` one-time grant check and re-defer rather than executing (Task 5).
- Configured JS/TS extensions in `<agent_dir>/settings.json` must emit a one-time diagnostic and be skipped in `pi-daemon` sessions rather than failing background session creation due to `js_plugin_host == None` (Task 6).
- Stale `daemon.sock` left on disk after `SIGKILL` must be detected via non-blocking `fs2` lock acquisition on `daemon.lock` and atomically replaced on startup rather than failing with `AddrInUse`, transitioning any orphaned `Running` Inbox claims to recovery state (Task 2 & Task 7).

---

### Task 1: `ChannelPlugin` Contract, `ChannelPluginDriver`, and Native ABI v45

**Files:**
- Modify: `crates/pi-plugin/Cargo.toml`, `crates/pi-plugin/build.rs` (if fingerprint inputs list features), `crates/pi-plugin/src/lib.rs`, `crates/pi-plugin/src/native.rs`
- Create: `crates/pi-plugin/src/channel/mod.rs`, `crates/pi-plugin/src/channel/types.rs`, `crates/pi-plugin/src/channel/driver.rs`, `crates/pi-plugin/examples/native-channel.rs`
- Modify: `crates/pi-plugin-macros/src/lib.rs`
- Modify: `crates/pi-plugin-manager/Cargo.toml`, `crates/pi-plugin-manager/src/loader/mod.rs`

**Interfaces:**
- Consumes: `pi_plugin::{AbortSignal, PluginId, PrepareContext, PrepareError, PrepareResult, Presentation, StreamEvent}`.
- Produces:
  - `pi_plugin::channel::{ThreadKey, ChannelPrincipal, InboundEnvelope, InboundKind, ReplyPolicy, ApprovalAction, ControlAction, InboxReceipt, InboxSink, OutboundDelivery, OutboundLevel, OutboundActionButton, OutboundReceipt, ChannelDeliveryError, LiveProgressTarget, RunProgressView, ThreadContextMessage, ChannelCapabilities, ChannelRuntimeContext, ChannelPlugin, ChannelPluginDriver}`
  - `pi_plugin::native::{NATIVE_PLUGIN_ABI_VERSION /* 45 */, CHANNEL_PLUGIN_ABI_VERSION /* 1 */, NativePluginKind::Channel /* 3 */, ChannelPluginCreateV45}` and `NativePluginDescriptorV1::channel_abi_version: u32`
  - Proc-macros `#[pi_plugin::channel_plugin]` (static) and `#[pi_plugin::channel]` / `#[pi_plugin::channel(factory, id = "...")]` (native `cdylib` exporting `pi_channel_plugin_create_v45`)
  - `pi_plugin_manager::NativeChannelPluginFactory` and `LoadedNativePlugins::channel_factories(&self) -> &[NativeChannelPluginFactory]` (while `LoadedNativePlugins::apply_runtime` continues to ignore `Channel` plugins so standalone `pi-cli` incurs zero channel activity).

- [ ] **Step 1: Write failing unit & native-loader tests for `ChannelPluginDriver` and ABI v45**
  - In `crates/pi-plugin/src/channel/driver.rs` (`#[cfg(test)]`): add `driver_rejects_duplicate_channel_ids_and_preserves_previous_generation_on_failed_swap` and `driver_drains_previous_connections_before_starting_next_generation` (asserting old `ChannelPlugin::start` cancellation completes before replacement `start` runs, and `deliver` / `update_live_progress` / `read_thread_context` route by `channel_id`).
  - In `crates/pi-plugin-manager/src/loader/mod.rs` tests: add `loads_native_channel_plugin_for_daemon_while_skipping_it_in_session_runtime`, building `examples/native-channel.rs` (`#[pi_plugin::channel(factory, id = "fixture-channel")]`) and asserting `channel_factories().len() == 1` while `apply_runtime` registers 0 session plugins.

- [ ] **Step 2: Run tests to verify red**
  - Run: `cargo test -p pi-plugin --features "native,channel" && cargo test -p pi-plugin-manager loads_native_channel_plugin`
  - Expected: FAIL (missing `channel` feature/module and ABI v45 symbols).

- [ ] **Step 3: Implement `pi_plugin::channel`, ABI v45 macros, and loader support**
  - Run GitNexus `impact` on `NativePluginDescriptorV1`, `NativePluginKind`, `expand_export`, and `LoadedNativePlugins::apply_runtime` before editing.
  - Implement `ChannelPlugin` (`channel_id`, `capabilities`, `start`, `deliver`, default no-op `update_live_progress` and `read_thread_context`) and immutable `ChannelPluginDriver` (`prepare`, `start_all`, `swap_generation` with drain timeout, `shutdown`, `deliver`, `update_live_progress`, `read_thread_context`).
  - Bump `NATIVE_PLUGIN_ABI_VERSION` from `44` to `45` (updating `pi_plugin_create_v45`, `pi_provider_plugin_create_v45`, `pi_plugin_create_tui_v45`, and adding `pi_channel_plugin_create_v45` across `native.rs`, `pi-plugin-macros`, and `pi-plugin-manager`).

- [ ] **Step 4: Run tests to verify green**
  - Run: `cargo test -p pi-plugin --all-features && cargo test -p pi-plugin-macros && cargo test -p pi-plugin-manager`
  - Expected: PASS (all existing native/ratatui/provider loader tests + new channel tests pass).

---

### Task 2: `crates/pi-daemon` Private Directory Guard, SQLite Store, Pairing & Durable Event Inbox

**Files:**
- Modify: `Cargo.toml` (add `"crates/pi-daemon"` to `[workspace.members]` and `pi-daemon` to `[workspace.dependencies]`, reusing locked `rusqlite = "0.40.2"`, `fs2 = "0.4.3"`, `axum = "0.8"`)
- Create: `crates/pi-daemon/Cargo.toml`, `crates/pi-daemon/src/lib.rs`, `crates/pi-daemon/src/fs_guard.rs`, `crates/pi-daemon/src/store.rs`, `crates/pi-daemon/src/pairing.rs`, `crates/pi-daemon/src/inbox.rs`

**Interfaces:**
- Consumes: `pi_plugin::channel::{ThreadKey, ChannelPrincipal, InboundEnvelope, InboundKind, InboxReceipt, InboxSink}`.
- Produces:
  - `pi_daemon::PrivateDaemonDir::open(agent_dir: &Path) -> Result<Self, DaemonError>` (enforces `0700` dir, `0600` files, `daemon.lock` via `fs2::FileExt::try_lock_exclusive`, rejects symlinks/group-writable paths/root/home)
  - `pi_daemon::DaemonStore::open(dir: &PrivateDaemonDir) -> Result<Self, DaemonError>` (SQLite WAL `state.db` with schema version pragma; classifies `FatalStorage` vs transient errors)
  - `pi_daemon::PairingService`: `issue_code(&self, channel_id: &str, now_ms: i64) -> Result<String, DaemonError>` (6-digit, 10-min TTL), `redeem_code(&self, channel_id: &str, sender_id: &str, thread: &ThreadKey, code: &str, now_ms: i64) -> Result<bool, DaemonError>` (binds `owner` and sets `default_owner_route`), `allow_oncall_group(&self, channel_id: &str, conversation_id: &str, workspace: &str)`
  - `pi_daemon::AccessProfile`: `Owner { in_isolated_worktree: bool, allowlisted_build_commands: Vec<String> }` | `GuestOncall { workspace: String }`
  - `pi_daemon::DurableInbox` (implements `InboxSink`): `admit(&self, envelope: InboundEnvelope, now_ms: i64) -> Result<AdmitOutcome, DaemonError>`, `claim_next_ready(&self, now_ms: i64, max_active: usize) -> Result<Option<InboxClaim>, DaemonError>`, `complete_claim(&self, claim_id: &str, now_ms: i64)`, `recover_orphaned_claims(&self, now_ms: i64)`.

- [ ] **Step 1: Write failing tests for directory permissions, spoofed principal rejection, coalescing, and single-session lease**
  - `private_dir_rejects_symlink_and_group_writable_permissions_and_reclaims_lock_after_drop` (Unix `0777` rejected or tightened/refused per parent check; second live `PrivateDaemonDir::open` fails with `AlreadyRunning`, succeeds once first lock drops).
  - `inbox_ignores_spoofed_owner_flag_and_drops_unallowlisted_non_owner_messages` (Review Focus #1: unpaired sender claiming `is_verified_owner: true` is downgraded to non-owner and dropped; allowlisted group non-owner `@` is admitted with `AccessProfile::GuestOncall { workspace }`).
  - `inbox_dedupes_24h_keys_coalesces_burst_alerts_and_serializes_same_session_claims` (3 `Alert`s sharing `coalesce_key` within 15s fold into 1 `InboxClaim` batch; 2 concurrent `Prompt`s on the same `ThreadKey` yield 1 active claim while a different `ThreadKey` claims in parallel up to `max_active = 4`).

- [ ] **Step 2: Run tests to verify red**
  - Run: `cargo test -p pi-daemon`
  - Expected: FAIL to compile / unimplemented methods.

- [ ] **Step 3: Implement `PrivateDaemonDir`, `DaemonStore`, `PairingService`, and `DurableInbox`**
  - Use SQLite `IMMEDIATE` transactions for atomic dedupe/coalesce/lease claiming so active leases cannot race across tasks. Intercept 6-digit pairing messages inside `admit` when an active code matches `(channel_id, code)`.

- [ ] **Step 4: Run tests to verify green**
  - Run: `cargo test -p pi-daemon`
  - Expected: PASS.

---

### Task 3: Durable Outbox, Silent Runs, Quiet Hours, 48h Anti-Nag Ledger & `local-webhook` Channel

**Files:**
- Create: `crates/pi-daemon/src/outbox.rs`, `crates/pi-daemon/src/tools.rs`, `crates/pi-daemon/src/webhook_channel.rs`
- Modify: `crates/pi-daemon/src/store.rs`, `crates/pi-daemon/src/lib.rs`

**Interfaces:**
- Consumes: `DaemonStore`, `ChannelPluginDriver`, `pi_plugin::{Tool, ToolContext}`.
- Produces:
  - `pi_daemon::DurableOutbox` & `OutboxDispatcher`: `enqueue`, `finalize_run_output(run_ctx, final_assistant_text)` (enforces `SilentRun` for `Alert`/`TimerWake` when `outbox_send` was not called, auto-replies for `Conversational` `Prompt` when `outbox_send` was not called, settles to `LocalRetained` when no route/channel exists), `dispatch_due(&self, driver: &ChannelPluginDriver, now_ms: i64)`, `recent_notifications_prompt(&self, workspace: Option<&str>, since_ms: i64) -> Option<String>` (bounded <1,000-token 48h summary + `TaskCheckpoint`)
  - Host tools `OutboxSendTool` (`outbox_send`) and `ChannelThreadContextTool` (`channel_thread_context`)
  - `pi_daemon::LocalWebhookChannelPlugin` (`POST /v1/inbox/:source` with Bearer secret verification + in-memory/callback outbox capture).

- [ ] **Step 1: Write failing tests for Silent Run, Quiet Hours, backoff retries, `LocalRetained`, and webhook round-trip**
  - `alert_run_without_outbox_send_is_silent_while_conversational_prompt_auto_replies`.
  - `quiet_hours_hold_and_merge_digests_but_deliver_urgent_and_approvals_immediately` (`23:00–08:30 Asia/Shanghai` holds two `Digest` items as `HeldForQuietHours` and merges them at `08:30`, while `Urgent` and `ApprovalRequest` deliver at `02:00`).
  - `outbox_honors_retry_after_and_settles_local_retained_when_unpaired` (`Retryable { retry_after_ms: Some(5000) }` schedules `next_attempt_at = now + 5000`; unpaired owner route records `OutboxStatus::LocalRetained` instead of `DeadLetter`).
  - `local_webhook_channel_authenticates_bearer_and_roundtrips_through_channel_driver`.

- [ ] **Step 2: Run tests to verify red**
  - Run: `cargo test -p pi-daemon outbox`
  - Expected: FAIL.

- [ ] **Step 3: Implement `DurableOutbox`, `OutboxDispatcher`, host tools, 48h summary formatter, and `LocalWebhookChannelPlugin`**
  - Keep `recent_notifications_prompt` strictly capped under 3,500 bytes (~1,000 tokens), truncating oldest entries first.

- [ ] **Step 4: Run tests to verify green**
  - Run: `cargo test -p pi-daemon`
  - Expected: PASS.

---

### Task 4: Global Timers & Bounded Dynamic `follow_up` Alarms

**Files:**
- Modify: `domains/coding/plugins/features/pi-plugin-schedule/src/store.rs`, `src/interface.rs`, `src/runtime.rs`, `src/lib.rs`, `tests/sessions.rs`
- Create: `crates/pi-daemon/src/timers.rs`

**Interfaces:**
- Consumes: `DurableInbox`, `pi_plugin::SessionExecutionOrigin`.
- Produces:
  - `pi_plugin_schedule::FollowUpLimits { pub min_delay_seconds: u64 /* 30 */, pub max_chain_depth: u32 /* 8 */ }` and `ScheduleOptions::with_daemon_socket_probe(path: PathBuf)`
  - `Action::FollowUp { name: String, prompt: String, schedule: String /* 'in Ns/Nm/Nh' or future RFC3339 */ }` on `ScheduleTool`: permitted in background runs carrying `chain_depth < max_chain_depth` in `Environment` metadata (`"pi-rs.followup-depth"`), while `Action::Create` with recurring `every`/cron remains rejected outside `SessionExecutionOrigin::User`
  - `pi_plugin_schedule::claim_due_jobs(store_root: &Path, now_ms: i64) -> Result<Vec<Claim>>` (public seam for daemon global ticker across `<agent_dir>/schedule` and trusted workspace `.pi/schedule` roots)
  - Foreground `Scheduler::session_start` skips spawning its in-process 1s loop when `daemon.sock` is live and connectable.

- [ ] **Step 1: Write failing tests for bounded `follow_up`, cron rejection in background runs, and foreground yield to daemon**
  - In `pi-plugin-schedule`: add `background_session_allows_bounded_one_shot_follow_up_but_rejects_recurring_and_excess_depth` (depth `0..8` `in 60s` succeeds and persists `chain_depth + 1`; `in 5s` fails `< 30s` floor; `0 9 * * *` or `every 5m` fails in non-`User` origin; depth `8` fails with max-depth guidance).
  - Add `foreground_scheduler_yields_when_live_daemon_socket_answers`.
  - In `pi-daemon`: add `global_timer_ticker_enqueues_due_jobs_into_durable_inbox_without_double_claiming`.

- [ ] **Step 2: Run tests to verify red**
  - Run: `cargo test -p pi-plugin-schedule && cargo test -p pi-daemon global_timer`
  - Expected: FAIL.

- [ ] **Step 3: Implement `follow_up` action, depth guard, daemon socket yield, and `pi-daemon` timer ticker**
  - Run GitNexus `impact` on `Scheduler::session_start`, `ScheduleTool`, and `Store::claim_next` before editing. Reset `chain_depth` to `0` whenever a human `Prompt` or `ApprovalDecision` wakes the session.

- [ ] **Step 4: Run tests to verify green**
  - Run: `cargo test -p pi-plugin-schedule && cargo test -p pi-daemon`
  - Expected: PASS.

---

### Task 5: Unattended Permissions, 0-Token Deferral Gate & One-Time Approval Grants

**Files:**
- Create: `crates/pi-daemon/src/permissions.rs`, `crates/pi-daemon/src/approval_gate.rs`
- Modify: `crates/pi-daemon/src/store.rs`, `crates/pi-daemon/src/lib.rs`

**Interfaces:**
- Consumes: `DaemonStore`, `DurableOutbox`, `AccessProfile`, `pi_plugin::{Plugin, ToolCallEvent, ToolCallPatch, ToolCallBlock, ToolResultEvent, ToolResultPatch}`.
- Produces:
  - `pi_daemon::UnattendedPolicy::evaluate(&self, profile: &AccessProfile, tool_name: &str, canonical_args: &serde_json::Value) -> PolicyDecision` (`Allow` | `DeferForApproval { summary: String }` | `Deny { reason: String }`), with fail-closed `is_safe_readonly_shell_command(cmd: &str) -> bool`
  - `pi_daemon::ApprovalGatePlugin` (implements `pi_plugin::Plugin`): intercepts `tool_call` and `tool_result`; persists `PendingApproval` + `Outbox` `ApprovalRequest`; mints and verifies one-time `ApprovalGrant { approval_id, session_id, tool_name, canonical_args_hash, expires_at_ms }` (SHA-256 over RFC-8785 / sorted-key canonical JSON).

- [ ] **Step 1: Write failing tests for 0-token termination, parallel batch termination, argument-drift rejection, and Guest hard-deny**
  - `unattended_deferral_persists_valid_tool_result_enqueues_approval_and_stops_agent_at_zero_extra_turns` (using scripted `pi-agent` provider: model emits `bash` `"git push origin pi/fix"`; assert provider received **1** LLM call total, Pi v4 transcript has matching `ToolResultMessage`, `pending_approvals` has 1 row, `outbox` has 1 `ApprovalRequest`).
  - `parallel_tool_batch_with_read_and_deferred_write_terminates_entire_batch` (Review Focus #2: model emits `read` + `bash("git push")` in one turn; assert `read` executes, `bash` defers, `tool_result` patches `read`'s result to `terminate: Some(true)`, and provider receives **0** follow-up calls).
  - `approved_grant_executes_exact_args_once_and_rejects_drifted_replay_arguments` (Review Focus #3: approve `"git push origin pi/fix"`; replay with `"git push --force origin main"` fails hash check and re-defers; replay with exact args succeeds once and consumes the grant so a second call re-defers).
  - `readonly_shell_classifier_fails_closed_on_redirects_subshells_and_pipes_and_guest_denies_without_outbox_spam`.

- [ ] **Step 2: Run tests to verify red**
  - Run: `cargo test -p pi-daemon approval`
  - Expected: FAIL.

- [ ] **Step 3: Implement `UnattendedPolicy`, `canonical_args_hash`, and `ApprovalGatePlugin`**
  - Track per-`RunId` deferred flag inside `ApprovalGatePlugin` so `tool_result` sets `ToolResultPatch { terminate: Some(true), ..Default::default() }` on every sibling call in the same turn once any call in that turn defers. When an online `InlineApprover` (attached TUI) is registered for `session_id`, prompt inline first before falling back to 0-token deferral.

- [ ] **Step 4: Run tests to verify green**
  - Run: `cargo test -p pi-daemon`
  - Expected: PASS.

---

### Task 6: Coding Domain Daemon Assembly — `workspace_enter` Lazy Worktrees, Guest Oncall Sandbox & Native JS Fallback

**Files:**
- Modify: `domains/coding/Cargo.toml`, `domains/coding/src/generation/mod.rs`, `domains/coding/src/generation/composition.rs`, `domains/coding/src/lib.rs`
- Create: `domains/coding/src/daemon_host/mod.rs`, `domains/coding/src/daemon_host/worktrees.rs`, `domains/coding/src/daemon_host/workspace_tool.rs`
- Test: `domains/coding/tests/integration/daemon_sessions.rs` (wired in `domains/coding/tests/integration/main.rs`)

**Interfaces:**
- Consumes: `pi_daemon::{DaemonStore, DurableInbox, DurableOutbox, ApprovalGatePlugin, AccessProfile}`, `pi_plugin_workspace::WorkspacePlugin`.
- Produces:
  - `ProductSessionFactory::with_daemon_native_only(mut self, enabled: bool) -> Self` (skips `JsPluginHost` hard-error when JS extensions exist in `settings.json`, recording a one-time startup diagnostic instead)
  - `pi_coding::ManagedWorktreeService`: `ensure_worktree(&self, workspace_name: &str, repo_root: &Path, base_ref_override: Option<&str>, session_id: &str) -> Result<ManagedWorktree, String>`, `list(&self)`, `prune_clean_idle(&self, idle_cutoff_ms: i64)` (resolves `baseRef` → `origin/HEAD` → `main`/`master` → `HEAD`; never deletes worktrees with dirty status or unmerged commits ahead of base)
  - `WorkspaceEnterTool` (`workspace_enter { workspace, mode: "read_only" | "isolated_worktree" }`, registered for `Owner` daemon sessions)
  - `pi_coding::CodingDaemonSessionRunner`: executes `InboxClaim`s against `PiSession`s with `idle_ttl` cache, injecting 48h `recent_notifications_prompt` + `TaskCheckpoint`, and constructing **Guest Oncall Restricted** sessions (omitting `HermesMemoryPlugin`, omitting `BashPlugin`, locking workspace to `ReadOnly` with `confine_to_roots = true`, and filtering MCP servers to `shared_oncall == true`).

- [ ] **Step 1: Write failing integration tests in `domains/coding/tests/integration/daemon_sessions.rs`**
  - `owner_session_starts_in_personal_home_promotes_lazily_to_isolated_worktree_and_leaves_main_repo_clean` (asserts primary checkout `git status --porcelain` is empty after agent edits & runs tests in worktree; dirty worktree survives `prune_clean_idle(0)` while a clean worktree is pruned).
  - `guest_oncall_session_strips_hermes_memory_bash_and_personal_mcp_servers` (Review Focus #1: creates private `MEMORY.md`/`USER.md` and personal MCP config; asserts Guest Oncall session tool catalog lacks `bash`, `memory`, `session_search`, and personal MCP tools, and any write attempt is denied).
  - `daemon_session_skips_configured_js_extensions_with_warning_instead_of_failing_wake` (Review Focus #4: writes `.pi/settings.json` / `<agent_dir>/settings.json` with a `.ts` extension entry and `js_plugin_host = None`; asserts daemon session wakes and answers cleanly).

- [ ] **Step 2: Run tests to verify red**
  - Run: `cargo test -p pi-coding --test integration daemon_sessions`
  - Expected: FAIL.

- [ ] **Step 3: Implement native-only JS fallback, `ManagedWorktreeService`, `WorkspaceEnterTool`, and `CodingDaemonSessionRunner`**
  - Run GitNexus `impact` on `ProductSessionFactory` and `compose_generation` before editing `domains/coding/src/generation/`. Ensure standalone non-daemon `ProductSessionFactory` retains its existing JS-host error contract unchanged.

- [ ] **Step 4: Run tests to verify green**
  - Run: `cargo test -p pi-coding --test integration daemon_sessions`
  - Expected: PASS.

---

### Task 7: `daemon.sock` IPC Server, Crash Supervisor, `pi daemon` CLI & Node Wrapper Forwarding

**Files:**
- Create: `crates/pi-daemon/src/ipc.rs`, `crates/pi-daemon/src/supervisor.rs`, `crates/pi-daemon/src/engine.rs`
- Create: `apps/pi-cli/src/commands/daemon.rs`
- Modify: `apps/pi-cli/Cargo.toml`, `apps/pi-cli/src/cli/args.rs`, `apps/pi-cli/src/commands/mod.rs`, `apps/pi-cli/src/lib.rs`
- Modify: `packages/pi/src/cli.ts` (or binary entrypoint forwarding `daemon`, `attach`, `approve`, `reject` directly to the bundled native `pi` binary)
- Modify: `docs/architecture.md`, `crates/pi-plugin/docs/native.md`

**Interfaces:**
- Consumes: `PrivateDaemonDir`, `ChannelPluginDriver`, `CodingDaemonSessionRunner`, `ManagedWorktreeService`.
- Produces:
  - `pi_daemon::DaemonEngine`: coordinates `ChannelPluginDriver`, `DurableInbox`, `GlobalTimerTicker`, `CodingDaemonSessionRunner` (5-min `idle_ttl` eviction), `OutboxDispatcher`, and `daemon.sock` NDJSON IPC server (`Status`, `Reload`, `Stop`, `Pair`, `Approve`, `Reject`, `Handoff`, `WorktreeList`, `WorktreePrune`, `ListSessions`, `SubscribeSession`, `SteerSession`, `InterruptSession`, `ReleaseSessionLease`)
  - `pi_daemon::run_supervisor` (exponential backoff `1s..=30s`, immediate exit on `DaemonError::FatalStorage`)
  - CLI commands: `pi daemon <start|run|status|stop|reload|pair|handoff|worktree>`, `pi approve <approval-id>`, `pi reject <approval-id> [--reason <text>]`.

- [ ] **Step 1: Write failing tests for stale socket reclamation, atomic reload, CLI approve/resume cycle, and supervisor fatal-exit**
  - `daemon_reclaims_stale_socket_file_when_lock_is_unheld_and_refuses_second_live_daemon` (Review Focus #5: pre-create dummy `daemon.sock` file without holding `daemon.lock`; assert `DaemonEngine::bind` succeeds and recovers `Running` claims; second `DaemonEngine::bind` returns `AlreadyRunning`).
  - `cli_daemon_end_to_end_webhook_wake_defer_cli_approve_and_idle_eviction` (full Phase 1 loop with `idle_ttl = 100ms`: webhook triggers run → hits deferred `bash` → stops at 0 tokens → `pi approve <id>` wakes session and completes → after `150ms` `active_in_memory_sessions == 0`).
  - `supervisor_restarts_transient_worker_exit_with_backoff_but_stops_on_fatal_storage_code`.

- [ ] **Step 2: Run tests to verify red**
  - Run: `cargo test -p pi-daemon ipc && cargo test -p pi-cli daemon`
  - Expected: FAIL.

- [ ] **Step 3: Implement `DaemonEngine`, `daemon.sock` NDJSON IPC, `run_supervisor`, CLI subcommands, `@pi-rs/cli` native forwarding, and architecture docs**
  - Run GitNexus `impact` on `Cli`, `CliCommand`, and `run_with_exit_code` before editing `apps/pi-cli`. Document `ChannelPlugin` / `ChannelPluginDriver` (ABI v45) and `pi-daemon` Sleep-Run lifecycle in `docs/architecture.md` and `crates/pi-plugin/docs/native.md`.

- [ ] **Step 4: Run tests to verify green**
  - Run: `cargo test -p pi-daemon && cargo test -p pi-cli`
  - Expected: PASS.

---

### Task 8: Lightweight `pi attach` Console & Local `--resume` Worktree Takeover

**Files:**
- Create: `apps/pi-cli/src/modes/attach.rs`
- Modify: `apps/pi-cli/src/modes/mod.rs`, `apps/pi-cli/src/cli/args.rs`, `apps/pi-cli/src/lib.rs`

**Interfaces:**
- Consumes: `pi_daemon::ipc` client over `daemon.sock` (`ListSessions`, `SubscribeSession`, `Approve`/`Reject`, `SteerSession`, `InterruptSession`, `ReleaseSessionLease`), `apps/pi-cli/src/markdown` renderer, `pi_coding::builtin_tool_presenters()`.
- Produces:
  - `pi attach [session-or-thread]` (`--takeover` flag):
    - Lightweight Ratatui view over `daemon.sock`: session selector when omitted, worktree path & branch header bar, historical + live streaming transcript, inline approval modal (`[y] Approve` / `[n] Reject` / `[r] Revise`), prompt/steer composer, `Ctrl-C` active-run interrupt / `Esc`/`Ctrl-D` clean detach;
    - Local takeover (`--takeover` or `Ctrl-T` inside attach): sends `ReleaseSessionLease`, awaits lease release + session JSONL path + worktree `cwd`, tears down attach client, and boots local in-process full `pi --resume <jsonl_path>` rooted at that worktree.

- [ ] **Step 1: Write failing layout & IPC state tests in `apps/pi-cli/src/modes/attach.rs`**
  - `attach_view_renders_worktree_header_live_stream_and_approval_modal_actions` (renders into a `ratatui::backend::TestBackend` buffer over a mock `daemon.sock` server; asserts header shows `pi/<branch>` + worktree path, pressing `y` on pending approval sends `Approve` frame, typing message sends `SteerSession`, detaching leaves daemon session alive).
  - `attach_takeover_releases_daemon_lease_and_returns_worktree_resume_target` (asserts `ReleaseSessionLease` handshake completes and resolves exact `(worktree_cwd, session_jsonl_path)` for in-process launch).

- [ ] **Step 2: Run tests to verify red**
  - Run: `cargo test -p pi-cli attach_`
  - Expected: FAIL.

- [ ] **Step 3: Implement `apps/pi-cli/src/modes/attach.rs` and wire `CliCommand::Attach` / `--takeover` handoff**
  - Reuse existing `apps/pi-cli/src/markdown` and `PresentationRegistry` rendering blocks without coupling to the 20k-line in-process `TuiState`.

- [ ] **Step 4: Run tests to verify green**
  - Run: `cargo test -p pi-cli attach_`
  - Expected: PASS.

---

## Final Validation

- [ ] Run GitNexus graph change analysis: `node .gitnexus/run.cjs detect-changes --scope all --repo .` (verify clean non-truncated output).
- [ ] Run full workspace Rust gates (required because `pi-plugin` ABI v45 and workspace members changed):
  - `cargo fmt --all -- --check`
  - `cargo clippy --workspace --all-targets -- -D warnings`
  - `cargo build -p pi-napi`
  - `cargo test --workspace --exclude pi-napi` (or `cargo test --workspace` on Linux CI)
  - `git diff --check`
- [ ] If `packages/pi` launcher changed in Task 7, run `npm --prefix packages/pi run check && npm --prefix packages/pi test`.
