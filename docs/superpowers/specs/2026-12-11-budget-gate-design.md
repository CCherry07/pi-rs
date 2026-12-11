# Pi-rs Budget Gate Design (`pi-plugin-budget`)

Date: 2026-12-11
Status: Approved (updated to zero-new-hook ABI 45 feature plugin architecture)
Compatibility classification: Deliberate Rust product extension implemented strictly on top of existing ABI 45 `pi_plugin::Plugin` hooks (`legacy/pi` has no spend budget gate; `crates/pi-*`, `domains/coding/settings`, Pi v4 JSONL session schema, and RPC wire formats remain completely unchanged).

---

## 1. Intent and Why

Users running `pi-rs` against paid API quotas (for example, a company-provided \$200/month allowance where any overrun is billed personally) currently have no runtime spend enforcement. `pi-rs` already computes per-request `UsageCost` and displays cumulative session spend in the TUI footer, but it never stops an interactive session, subagent tree, compaction call, branch summary, or unattended `pi-daemon` / scheduled task from overspending.

This feature delivers a **self-contained, human-centered spend budget gate plugin (`plugins/features/pi-plugin-budget`)** that protects two real failure modes at the same time:

1. **Preventing runaway bursts** within a busy or quiet stretch (without forcing humans to guess unintuitive per-prompt or per-session dollar numbers).
2. **Enforcing cross-session and unattended cumulative spend** across concurrent CLI terminals, subagents, background compactions/summaries, and Always-On `pi-daemon` / scheduled runs.

The core user mental model is deliberately simple: define an explicit budget cycle with a start and end date (for example, `2026-12-01` to `2026-12-31`, \$200 total), and optionally layer a user-sized sliding pacing window inside that cycle (for example, `7d` set to \$30 during a light week, adjusted live to \$90 during a heavy week).

---

## 2. Goals, Non-Goals, and Anti-Goals

### Goals

- **100% pure ABI 45 plugin — zero new `Plugin` hooks**: Implement all pre-flight gating and post-flight accounting using existing ABI 45 `pi_plugin::Plugin` callbacks (`input`, `turn_start`, `turn_end`, `message_end`, `session_start`, `session_before_compact`, `session_compact`, `session_before_tree`, `session_tree`) and `/budget` slash command registration. Leave `crates/pi-core`, `crates/pi-plugin`, `crates/pi-agent`, `crates/pi-runtime`, `crates/pi-session-store`, `crates/pi-session`, `crates/pi`, and `domains/coding/settings` untouched.
- **First-party feature crate with dual `rlib` + `cdylib` packaging**: Live in `plugins/features/pi-plugin-budget`, statically wired into `domains/coding` (`ProductSessionFactory`) by default so it works out of the box (sleeping with zero overhead when `<agent_dir>/budget.json` is absent), while providing an optional `native` feature + `examples/budget_cdylib.rs` (`#[pi_plugin::native_plugin]`) target just like `pi-plugin-feishu`.
- **Self-contained plugin storage**: Own `<agent_dir>/budget.json` (configuration) and `<agent_dir>/budget.db` (SQLite WAL ledger), keeping `pi-settings` free of budget schema and making budget inherently immune to project `.pi/settings.json` overrides.
- **Explicit cycle bounds with human-friendly dates**: Every budget rule specifies `start` and `end`. Date-only values (`YYYY-MM-DD`) are double-inclusive for humans (covering `end` through `23:59:59.999` local time) and converted internally to half-open `[start_ms, end_exclusive_ms)` intervals so consecutive cycles never overlap or drop a day.
- **Custom-length sliding pacing window inside the cycle**: Users can attach an optional sliding pacing window of any `<N>h` or `<N>d` duration (e.g., `5d`, `7d`, `10d`, `14d`), clamped strictly to `[max(cycle_start, min(now, cycle_end) - window_len), min(now, cycle_end)]` so previous-cycle spend never leaks into a new cycle.
- **Global pool + optional per-provider rules**: Works out of the box with a single global budget; optionally supports independent rules per provider (`providers.<provider-id>`). Strictest matching rule wins — raising a pacing window can never pierce the cycle limit.
- **Subscription/OAuth separation**: Flat-rate subscription and OAuth-authenticated providers (`github-copilot`, `openai-codex`, `kimi-coding`, `anthropic-oauth`, and OAuth-authenticated `anthropic` detected via `<agent_dir>/auth.json`) do not consume or get blocked by the `global` paid-API pool unless explicitly configured under `providers.<id>`.
- **Cross-process consistency & live adjustment**: Multiple terminals, subagents, compaction/tree summaries, and `pi-daemon` share `<agent_dir>/budget.db`. Adjusting limits via `/budget` or editing `<agent_dir>/budget.json` takes effect immediately before the next turn across all running processes without restart.
- **Fail-closed safety**: When a budget file exists/is active, ledger read/open failures or startup JSON syntax errors in `<agent_dir>/budget.json` fail closed rather than silently running unprotected.
- **Invoice calibration**: Provide `/budget sync` to align the current cycle's local estimate with actual company/provider billing portals.
- **Clean, non-retryable hard stop & TUI/Starline footer compatibility**: Warn at `warnAt` (default `80%`); at `100%`, let any already in-flight request finish and settle, then block the next turn before provider transport without auto-retry. Wire generic `UiNotification::Status` into `apps/pi-cli`'s TUI bridge so both the stock Pi footer and `starline` (`ExtensionStatuses` pill) render live budget status cleanly.

### Non-Goals

- **No new `Plugin` / `ProviderPlugin` hooks or ABI version bump**: Stay strictly on Native Plugin ABI 45.
- **No micro-budget knobs**: Exclude `perRunUsd`, `perSessionUsd`, and `maxTurns` from the budget gate.
- **No per-project / per-workspace budget overrides**: Budget is a global user-wallet control stored solely in `<agent_dir>/budget.json`.
- **No top-level `pi budget` CLI flag switches**: Keep `apps/pi-cli` plugin-agnostic; users manage budget interactively via `/budget` or directly via `<agent_dir>/budget.json` (matching `starline` / `tidy`).
- **No silent model downgrade or inline Enter-to-bypass popup at 100%**.
- **No interception of out-of-loop low-level plugin side-calls** (`ctx.models.classify` / `generate_images` / `session.complete` invoked directly by third-party plugins that do not attach usage via `ToolContext::record_usage`), which is the conscious trade-off of keeping `pi-plugin` ABI 45 untouched.

### Anti-Goals (Failure Conditions)

- Adding custom hooks to `crates/pi-plugin` or budget-specific logic to `crates/pi-*`, `domains/coding/settings`, or `apps/pi-cli`.
- Auto-retry (`AgentSession` retry) retrying a budget rejection, or materializing an unsaved interactive TUI session on disk when Turn 1 is rejected in `input`.
- A syntax error in `<agent_dir>/budget.json` (at startup or mid-session) or a corrupted `budget.db` silently disabling an active budget gate.
- Flat-rate subscription / OAuth usage accidentally eating up or being locked out by a paid API `global` budget.
- Leaking the owner's private dollar balances/limits into a shared `GuestOncall` group thread in `pi-daemon`.
- Silently recording `\$0.00` for an unpriced custom/enterprise gateway under an active budget without alerting the user.

---

## 3. Architectural Constraints

1. **Zero edits to core crates (`crates/*`) and `pi-settings`**:
   - `crates/pi-core`, `crates/pi-plugin` (ABI 45), `crates/pi-agent`, `crates/pi-runtime`, `crates/pi-session-store`, `crates/pi-session`, and `crates/pi` remain 100% unmodified.
   - `crates/pi/tests/dependency_graph.rs` continues to pass unchanged.
2. **Thin, plugin-agnostic `apps/pi-cli` shell**:
   - The only change in `apps/pi-cli` is completing the generic `PluginUiBridge::notification` handler for `UiNotification::Status { key, text }` in `apps/pi-cli/src/tui/extensions/bridge.rs` and `ExtensionSurface` (`apps/pi-cli/src/tui/extensions/surface/mod.rs`), benefiting any native Rust plugin without mentioning `"budget"`.
3. **Pi v4 session & tool-call pairing invariants**:
   - Blocking happens only at `input` (before a run starts), `turn_end` (`continue_run: Some(false)` after tool results of Turn `N` are committed), `turn_start` (`ctx.session.abort()` before Turn `N+1` polls `stream_fn`), `session_before_compact` (`cancel: true`), and `session_before_tree` (`cancel: true`). Prior tool calls always have matching persisted tool results; zero dangling tool calls can ever be emitted.
4. **Coexistence with external native `cdylib` load**:
   - In `domains/coding`, `ProductSessionFactory` skips registering the built-in `BudgetPlugin` if an external native plugin with `PluginId("pi-plugin-budget")` was explicitly loaded, preventing duplicate-ID errors when testing or running the standalone `cdylib`.

---

## 4. Approaches Considered

1. **Zero-New-Hook ABI 45 Feature Plugin (`plugins/features/pi-plugin-budget`) + Generic TUI Status Bridge (Picked)**:
   - Uses existing `input` + `turn_start` (`ctx.session.abort()` against `agent_loop.rs`'s `biased; signal.wait()` branch) + `turn_end` (`continue_run: Some(false)`) + `session_before_compact` / `session_before_tree` for pre-flight blocking, and `message_end` + `session_compact` + `session_tree` for post-flight accounting into `<agent_dir>/budget.db`, with self-contained `<agent_dir>/budget.json`.
   - **Pros**: Zero changes to `pi-plugin` ABI 45 or core runtime crates; zero `pi-settings` coupling; supports both built-in `rlib` and standalone `cdylib`; covers main turns, tool loops, subagents, compaction, branch summaries, `pi-daemon`, and schedules.
   - **Trade-off**: Third-party plugins making raw out-of-band `classify`/`generate_images`/`session.complete` calls without `ToolContext::record_usage` are outside Agent/Session hooks (acceptable and explicitly documented).
2. **Adding Custom `RequestGate` Trait or `before_model_request` / `after_model_usage` Hooks to `pi-plugin` (Rejected)**:
   - **Why rejected**: Expands core `pi-plugin` contract / ABI beyond Pi's extension model when existing ABI 45 hooks already cover all interactive, subagent, compaction, branch-summary, and daemon turns cleanly.
3. **Using `ProviderPlugin::before_provider_request` or Centralized `pi-daemon` Ledger (Rejected)**:
   - `ProviderPlugin` cannot register `/budget` commands, swallows `before_provider_request` errors as diagnostics (`crates/pi-plugin/src/plugin/provider.rs`), and receives `after_provider_response` before SSE stream tokens/costs exist. Centralizing in `pi-daemon` breaks standalone CLI use when daemon is not running.

---

## 5. Detailed Design

### 5.1 Budget Cycle, Sliding Pacing Window & Subscription Semantics

#### Time Boundaries

Each budget rule defines an explicit cycle `start` and `end`:

- **Date-only strings (`YYYY-MM-DD`)**: Interpreted in configured IANA `timezone` (defaulting to system local timezone). User-facing semantics are **double-inclusive**: `start = "2026-12-01"`, `end = "2026-12-31"` covers `2026-12-01 00:00:00.000` through `2026-12-31 23:59:59.999`. Internally converted to half-open `[start_ms, end_exclusive_ms)` where `end_exclusive_ms` is `(end + 1 day) 00:00:00.000` in that timezone.
- **Explicit RFC3339 timestamps** (with time and offset, e.g., `2026-12-01T09:00:00+08:00`): Treated directly as half-open `[start_ms, end_exclusive_ms)`.
- Validation requires `start_ms < end_exclusive_ms`.

#### Cycle Rollover & Out-of-Range Behavior

- **`autoRenew: true` (default)**: When `now_ms >= end_exclusive_ms`, advance to the active cycle containing `now_ms`:
  - **Calendar-month detection**: If both `start` and `end` are date-only AND `(start_date, end_date + 1 day)` represents an exact calendar-month boundary (same day-of-month `D` in consecutive months, or `1st` through last day of that month — e.g., `2026-12-01`..`2026-12-31` or `2026-12-15`..`2027-01-14`), advance by whole calendar months, clamping `D` to the target month's last day (`01-31` -> `02-28`/`02-29`).
  - **General span**: Otherwise, date-only rules advance by exact calendar-day count in the configured timezone (DST-safe), and RFC3339 rules advance by exact `end_exclusive_ms - start_ms`.
- **`autoRenew: false`**: Fixed one-shot date range. When `now_ms >= end_exclusive_ms`, **fail closed** (block with message stating the budget cycle ended on `<end>` and instructing how to update dates or run `/budget off`).
- **Before start (`now_ms < start_ms`)**: Rule is scheduled/inactive until `start_ms` (`/budget` displays `starts YYYY-MM-DD`).

#### Sliding Pacing Window Inside the Cycle

Optional `window` on any rule:

- `length`: Positive integer + `h` (hours) or `d` (days), e.g., `"24h"`, `"3d"`, `"5d"`, `"7d"`, `"10d"`, `"14d"`.
- `limitUsd`: Non-negative finite `f64`.
- Active window bounds at `now_ms` inside `[cycle_start_ms, cycle_end_exclusive_ms)`:
  - `win_end_ms = min(now_ms, cycle_end_exclusive_ms)`
  - `win_start_ms = max(cycle_start_ms, win_end_ms - window_length_ms)`
- Both `cycle_spend < cycle_limit_usd` AND `window_spend < window_limit_usd` must hold; effective remaining allowance is `min(cycle_remaining, window_remaining).max(0.0)`.

#### Subscription & OAuth Separation

- Built-in `SubscriptionClassifier` treats a provider as subscription/flat-rate when:
  1. `provider_id` is one of `"github-copilot"`, `"openai-codex"`, `"kimi-coding"`, `"anthropic-oauth"`, OR
  2. `<agent_dir>/auth.json` (mtime-cached read-only check of `"type"` field, never retaining secret tokens) shows `"type": "oauth"` with a non-empty token for `provider_id` (covering OAuth-authenticated `"anthropic"`).
  *(Embedders/tests can also inject a custom `SubscriptionClassifier` closure.)*
- `spend_events` records `is_subscription` (`0` or `1`).
- When `is_subscription == true`:
  - Skip the `global` rule in pre-flight checks, and filter `WHERE is_subscription = 0` when summing `global` spend.
  - Still evaluate and debit `providers.<provider_id>` if the user explicitly configured a rule for that provider.

---

### 5.2 Plugin Configuration (`<agent_dir>/budget.json`) & Fail-Closed Error Semantics

Configuration lives in `<agent_dir>/budget.json` (written atomically via temp-file + `0600` permissions + rename):

```json
{
  "enabled": true,
  "warnAt": 0.8,
  "timezone": "Asia/Shanghai",
  "unpricedModels": "warn",
  "global": {
    "start": "2026-12-01",
    "end": "2026-12-31",
    "autoRenew": true,
    "limitUsd": 200.0,
    "window": {
      "length": "7d",
      "limitUsd": 30.0
    }
  },
  "providers": {
    "anthropic": {
      "start": "2026-12-15",
      "end": "2027-01-14",
      "autoRenew": true,
      "limitUsd": 200.0,
      "window": {
        "length": "5d",
        "limitUsd": 40.0
      }
    }
  }
}
```

#### Live Cross-Process Pickup & Fail-Closed Rules

`FileBudgetConfigStore` caches `(mtime, len, ConfigLoadState)` for `<agent_dir>/budget.json` and checks `fs::metadata` before each gate evaluation and `/budget` command:

1. **`<agent_dir>/budget.json` does not exist** (or valid JSON with `enabled: false` or empty rules): Gate is inactive; zero SQLite writes or blocking. (`budget.db` is opened lazily only when budget is active or `/budget` is invoked.)
2. **Malformed JSON or invalid rule in `<agent_dir>/budget.json` at startup** (no prior valid config cached): Enter `ConfigLoadState::FailedStartup(reason)` — pre-flight checks **fail closed** with an explicit error pointing to `<agent_dir>/budget.json` and the parse/validation message.
3. **Malformed JSON or invalid edit mid-session** (after a valid config was loaded): Retain the last valid `BudgetConfig` so protection stays active, and emit a warning diagnostic/notification.
4. **`<agent_dir>/budget.db` open/read/corruption failure while budget is active**: Pre-flight checks **fail closed** with a clear ledger-unavailable error; post-flight `after_usage` logs/notifies the write error without losing the completed response.

---

### 5.3 Enforcement & Accounting via Existing ABI 45 `Plugin` Hooks

`BudgetPlugin` resolves `<agent_dir>` from `Environment` metadata key `"pi-rs.agent-dir"` (in `PrepareContext::env()` when loaded as a `cdylib`, or via explicit constructor options from `domains/coding` / SDK callers) and implements the following standard ABI 45 callbacks:

#### Pre-Flight Enforcement (Zero Network Bytes Sent, Zero Auto-Retry)

Active model & catalog pricing are read via `ctx.models.current()` / `ctx.models.selection()` (with `BeforeAgentStartEvent` also supplying `provider_id`/`model_id`).

1. **`input(ctx: InputContext, event: InputEvent)`**:
   - Skip slash commands (`event.text.trim_start().starts_with('/')`) and shell shorthand (`!`) so `/budget` and shell commands always remain usable when blocked! *(Note: extension commands like `/budget` already run before `input` in `AgentSession::prepare_text_command`, and skipping `/` in `input` also protects built-in frontend slash commands and queued checks.)*
   - In `PresentationMode::Tui`, if pre-flight check rejects: emit `ctx.ui.notify(NoticeLevel::Error, reason)`, refresh footer status to `[BLOCKED]`, and return `Ok(InputPatch::Handled)`. This prevents starting a run or materializing an unsaved draft session on disk.
   - In non-TUI modes (`Print`, `Rpc`), let execution reach `turn_start` so `pi -p "..."` and programmatic callers receive a real failed `AssistantMessage` (`StopReason::Aborted` with `error_message = Some(reason)`) and non-zero CLI exit code.
2. **`turn_end(ctx: AgentPluginContext, event: TurnEndEvent)`**:
   - After `message_end` has debited the just-completed turn, if `event.boundary.as_ref().is_some_and(|b| b.continue_run)` (meaning tool calls or queued continuation would enter another turn) AND the budget is now breached:
     - Record pending block notice, notify `ctx.ui.notify(NoticeLevel::Error, reason)`, refresh footer status, and return `BoundaryResult { continue_run: Some(false), entries: None }` so the multi-turn loop stops cleanly right after Turn `N`'s tool results are persisted.
3. **`turn_start(ctx: AgentPluginContext, _event: TurnStartEvent)`**:
   - Authoritative pre-request backstop covering all non-`input` or non-TUI entries (`pi -p`, RPC, `IsolatedSession` subagents, `pi-daemon` / scheduled jobs, `continue` runs, and any continuation not stopped by `turn_end`).
   - If pre-flight check rejects: store the rejection `reason` keyed by `ctx.run_id()` in plugin state, emit `ctx.ui.notify(NoticeLevel::Error, reason)` (when UI is present), fire `BudgetAlertSink` if attached, and call `ctx.session.abort()`.
   - Because `AgentLoop::stream_assistant_response` (`crates/pi-agent/src/agent_loop.rs:797`) executes `tokio::select! { biased; () = signal.wait() => ... }`, aborting in `turn_start` deterministically takes the abort branch **before** `services.stream_fn.call(...)` is ever polled — zero HTTP bytes sent and zero auto-retry (`StopReason::Aborted` is never retried).
4. **`message_end(ctx: AgentPluginContext, event: MessageEndEvent)` (Abort Message Reason Patch)**:
   - If `event.message` is `Message::Assistant(assistant)` with `assistant.stop_reason == StopReason::Aborted` and plugin state holds a stored rejection `reason` for `ctx.run_id()`, return `MessageEndPatch` replacing `assistant.error_message` with `Some(reason)`.
   - Result: `pi -p` exits non-zero printing `reason`; subagents return `reason` to their parent; `pi-daemon` observes `reason` as the run finish error.
5. **`session_before_compact` & `session_before_tree`**:
   - `session_before_compact`: if pre-flight check rejects, notify error and return `Ok(Some(SessionBeforeCompactResult { cancel: true, compaction: None }))`.
   - `session_before_tree`: when `event.preparation.user_wants_summary` is `true` and pre-flight check rejects, notify error and return `Ok(Some(SessionBeforeTreeResult { cancel: true, ..Default::default() }))` (pure branch navigation without LLM summary `user_wants_summary == false` is never blocked!).

#### Post-Flight Accounting, Warnings & Unpriced Detection

 Origin label is derived from `ctx.session.execution_origin()` (`"user"` vs `"subagent"`, overridden by host option `"daemon"` when constructed by `daemon_host`, and `"compaction"` / `"branch_summary"` for session summary hooks):

1. **`message_end(ctx: AgentPluginContext, event: MessageEndEvent)`**:
   - `Message::Assistant(assistant)`: when `assistant.usage.total_tokens > 0 || assistant.usage.cost.total > 0.0`, record `SpendEvent` using `assistant.provider`, `assistant.model`, and `assistant.usage`.
   - `Message::ToolResult(tool_result)`: when `tool_result.usage` is `Some(usage)` with `usage.total_tokens > 0 || usage.cost.total > 0.0`, record `SpendEvent` attributed to active model selection.
2. **`session_compact(ctx: &SessionPluginContext, event: &SessionCompactEvent)`**:
   - When `event.compaction_entry.usage` is `Some(usage)` with non-zero tokens/cost, record `SpendEvent` (`origin = "compaction"`).
3. **`session_tree(ctx: &SessionPluginContext, event: &SessionTreeEvent)`**:
   - When `event.summary_entry.as_ref().and_then(|e| e.usage.as_ref())` has non-zero tokens/cost, record `SpendEvent` (`origin = "branch_summary"`).
4. **Warnings & unpriced models**:
   - After each recorded `SpendEvent`, evaluate active rules:
     - Crossing `warnAt` (`>= warnAt` and `< 1.0`): notify once per `(scope_key, cycle_start_ms, kind)` per session via `ui.notify(NoticeLevel::Warning, ...)` and persistently via `alert_latches` for `BudgetAlertSink` (re-arming if user raises `limitUsd` above threshold).
     - `unpricedModels` (`"warn"` default | `"ignore"` | `"block"`): on budgeted non-subscription calls, `"warn"` emits a once-per-session-per-model warning when `total_tokens > 0 && cost.total == 0.0 && total_from_provider != Some(true)`; `"block"` rejects pre-flight when `ctx.models.current()` is `None` (unlisted) or has all `ModelCost` rates `== 0.0`.
   - Refresh TUI footer status when `ui.presentation_mode() == PresentationMode::Tui`.

---

### 5.4 SQLite WAL Ledger (`<agent_dir>/budget.db`)

`plugins/features/pi-plugin-budget` features:

- `default = []`: zero-disk core (`InMemoryBudgetStore`, `InMemoryBudgetConfigStore`, `Clock`, cycle/window engine, `BudgetService`, `BudgetPlugin`).
- `sqlite = ["dep:rusqlite"]`: `SqliteBudgetStore` (`0600` permissions on Unix, `WAL`, `synchronous = NORMAL`, `busy_timeout = 5000`, `BEGIN IMMEDIATE` writes) + `FileBudgetConfigStore` + `auth.json` OAuth reader.
- `native = ["pi-plugin/native", "sqlite"]`: enables `examples/budget_cdylib.rs` (`#[pi_plugin::native_plugin]`).

Tables in `<agent_dir>/budget.db`:

- `schema_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL)` (`schema_version = '1'`)
- `spend_events (id INTEGER PRIMARY KEY AUTOINCREMENT, timestamp_ms INTEGER NOT NULL, provider_id TEXT NOT NULL, model_id TEXT NOT NULL, is_subscription INTEGER NOT NULL DEFAULT 0, session_id TEXT, run_id TEXT, origin TEXT NOT NULL, input_tokens INTEGER NOT NULL, output_tokens INTEGER NOT NULL, cache_read_tokens INTEGER NOT NULL, cache_write_tokens INTEGER NOT NULL, cost_usd REAL NOT NULL, cost_from_provider INTEGER NOT NULL)` with indexes on `(is_subscription, timestamp_ms)` and `(provider_id, timestamp_ms)`.
- `calibrations (id INTEGER PRIMARY KEY AUTOINCREMENT, timestamp_ms INTEGER NOT NULL, scope_key TEXT NOT NULL, cycle_start_ms INTEGER NOT NULL, delta_usd REAL NOT NULL, note TEXT)` with index on `(scope_key, cycle_start_ms)`.
  - `/budget sync <actual_usd> [--provider <id>]` inserts `delta_usd = actual_usd - current_cycle_spend` for `(scope_key, cycle_start_ms)`, adjusting **cycle total** (`clamped >= 0.0`) without distorting the short-term sliding pacing window.
- `alert_latches (scope_key TEXT NOT NULL, cycle_start_ms INTEGER NOT NULL, alert_kind TEXT NOT NULL, fired_at_ms INTEGER NOT NULL, limit_usd REAL NOT NULL, PRIMARY KEY (scope_key, cycle_start_ms, alert_kind))`.

---

### 5.5 Commands, Generic TUI Footer Bridge & `domains/coding` / `pi-daemon` Wiring

#### `/budget` Slash Command

- `/budget` — Show active global & provider rules (cycle dates, remaining days, cycle spend/limit, sliding window length + spend/limit, effective remaining, and cycle breakdown by provider/origin).
- `/budget set <usd> --from <YYYY-MM-DD> --to <YYYY-MM-DD> [--window <dur>:<usd>] [--no-renew] [--provider <id>]` — Configure a cycle rule (creates `<agent_dir>/budget.json` if absent and sets `enabled: true`).
- `/budget window <usd> [--length <dur>] [--provider <id>]` / `/budget window off [--provider <id>]` — Live-adjust or remove the sliding pacing window.
- `/budget limit <usd> [--provider <id>]` — Live-adjust the cycle limit.
- `/budget sync <usd> [--provider <id>]` — Calibrate active cycle spend to external billing portal.
- `/budget on` / `/budget off` — Enable or disable the budget gate.

#### Generic `UiNotification::Status` Plumbing in `apps/pi-cli`

- Implement `PluginUiBridge::notification` on `PluginUiService` (`apps/pi-cli/src/tui/extensions/bridge.rs`) to forward `UiNotification::Status { key, text }` as `SurfaceRequest::Status { key, text }` (falling back to `notify` for `UiNotification::Notify`).
- Store `host_statuses: BTreeMap<String, String>` on `ExtensionSurface` (`apps/pi-cli/src/tui/extensions/surface/mod.rs`), updating/removing entries on `SurfaceRequest::Status` (`visual_dirty = changed`) and returning them alongside JS `_statuses` in `ExtensionSurface::extension_statuses()`.
- Because both stock Pi footer (`apps/pi-cli/src/tui/footer.rs`) and `starline` (`TuiHost::extension_statuses()`) consume `extension_statuses()`, `BudgetPlugin` calling `ui.notification(UiNotification::Status { key: "budget".into(), text })` (restricted to `PresentationMode::Tui`) automatically renders in both footers with zero budget coupling in `apps/pi-cli`.

#### `domains/coding` & `pi-daemon` Wiring

- `ProductSessionFactory` (`domains/coding/src/generation/composition.rs`) registers `BudgetPlugin` (skipped if `native_plugins` already contains `PluginId("pi-plugin-budget")`), automatically covering interactive TUI, print, RPC, `pi-plugin-subagents` child sessions, and `pi-daemon` / scheduled runs.
- `domains/coding/src/daemon_host/mod.rs` attaches a `BudgetAlertSink` to `BudgetService` and marks daemon-owned sessions with `origin = "daemon"`:
  - Deduplicated `warnAt` and breach alerts enqueue to `OutboxTarget::DefaultOwner` with `OutboundLevel::Digest` (respecting Quiet Hours).
  - When a `AccessProfile::GuestOncall` group claim is blocked by budget, detailed dollar numbers go only to `OutboxTarget::DefaultOwner`, while the group receives a generic sanitized notice (`"Service budget limit reached; the administrator has been notified."`).

---

## 6. What's Left to the Builder

- Internal module split inside `plugins/features/pi-plugin-budget` (`clock.rs`, `config.rs`, `window.rs`, `store.rs`, `service.rs`, `command.rs`, `plugin.rs`).
- Exact `Clock` trait & deterministic test helpers for calendar-month clamping, DST transitions, `[max(start, now - len), min(now, end)]` clamping, and expiry fail-closed tests.
- SQLite connection synchronization details (`Mutex<Connection>` vs per-operation WAL connection with `busy_timeout = 5000`).
- Human-readable formatting polish of `/budget` status tables and footer pill text (`budget 7d $12.4/$30 · $82.4/$200`, `[!]` at `>= warnAt`, `[BLOCKED]` at `>= 100%`).
- Updating `docs/architecture.md` to document `pi-plugin-budget` and `apps/pi-cli` `UiNotification::Status` bridge support.
