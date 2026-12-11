# Budget Gate Plugin (`pi-plugin-budget`) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Build a self-contained ABI 45 spend budget gate plugin (`plugins/features/pi-plugin-budget`) with explicit start/end cycles, custom-length sliding pacing windows, shared SQLite WAL accounting across sessions/subagents/compactions/`pi-daemon`, `/budget` live controls, and TUI/Starline footer status display.

**Architecture:** Keep `crates/pi-*` (ABI 45) and `domains/coding/settings` completely untouched. Complete the generic `UiNotification::Status` bridge in `apps/pi-cli`'s TUI extension surface, implement all budget cycle/window math, `<agent_dir>/budget.json` live mtime config, `<agent_dir>/budget.db` SQLite WAL ledger, OAuth/subscription exclusion, and `/budget` command inside `plugins/features/pi-plugin-budget` using standard ABI 45 `Plugin` hooks (`input`, `turn_start`, `turn_end`, `message_end`, `session_start`, `session_before_compact`, `session_compact`, `session_before_tree`, `session_tree`), then wire `BudgetPlugin` into `domains/coding` (`ProductSessionFactory` and `daemon_host`).

**Tech Stack:** Rust 2024 (`rust-version = "1.98"`), `pi-core`, `pi-plugin` (ABI 45), `chrono` `0.4.45`, `chrono-tz` `0.10.4`, `rusqlite` `0.40.2` (`bundled`, optional `sqlite` feature), `async-trait`, `serde` / `serde_json`, `thiserror`.

**Spec:** `docs/superpowers/specs/2026-12-11-budget-gate-design.md`

## Global Constraints

- **Zero edits to core crates and `pi-settings`:** Do not modify `crates/pi-core`, `crates/pi-plugin` (ABI 45), `crates/pi-agent`, `crates/pi-runtime`, `crates/pi-session-store`, `crates/pi-session`, `crates/pi`, or `domains/coding/settings`. `cargo test -p pi --test dependency_graph` must pass unchanged.
- **Plugin-agnostic `apps/pi-cli`:** Only generic `UiNotification::Status` plumbing may enter `apps/pi-cli`; zero `"budget"` strings or budget switches in `apps/pi-cli`.
- **Canonical plugin ID & storage paths:** Plugin ID is `"pi-plugin-budget"`; config path is `<agent_dir>/budget.json` (`0600` on Unix); ledger path is `<agent_dir>/budget.db` (`0600` on Unix, `PRAGMA journal_mode = WAL`, `PRAGMA synchronous = NORMAL`, `PRAGMA busy_timeout = 5000`, `BEGIN IMMEDIATE` writes).
- **Exact spec defaults:** `warnAt = 0.8` (valid `(0.0, 1.0]`), `autoRenew = true`, `unpricedModels = "warn"` (`"warn" | "ignore" | "block"`), `timezone = system local` (optional IANA string), static flat-rate subscription providers = `["github-copilot", "openai-codex", "kimi-coding", "anthropic-oauth"]` plus dynamic `"type": "oauth"` entries in `<agent_dir>/auth.json`.
- **Fail-closed safety:** Absent `<agent_dir>/budget.json` is inactive; malformed `<agent_dir>/budget.json` at startup or `<agent_dir>/budget.db` open/read errors while budget is active MUST fail closed; mid-session malformed `<agent_dir>/budget.json` retains the last valid config and warns.
- **GitNexus workflow (`AGENTS.md`):** Run `node .gitnexus/run.cjs impact "<symbol>" --direction upstream --repo .` before editing existing functions/methods (confirm `UNKNOWN` via text search), and run `node .gitnexus/run.cjs detect-changes --scope all --repo .` before every `git commit`.

## Review Focus

1. **Month-end anchor drift on `autoRenew: true` (`2027-01-31` -> `2027-02-28` -> `2027-03-31`):** Advancing month-by-month from the clamped February date would permanently pin March and future months to the 28th instead of restoring the 31st; renewal must compute `anchor_start + k months` from the configured anchor dates (tested in Task 2).
2. **DST transition day on date-only cycles/windows (`America/New_York` 23h spring-forward / 25h fall-back):** Adding `N * 86_400_000 ms` to local midnight shifts cycle boundaries to `01:00` or `23:00`; date-only cycle boundaries must resolve local calendar midnight in the configured timezone (tested in Task 2).
3. **Downward `/budget sync` calibration (`actual_usd < current_cycle_spend`) and negative/NaN inputs:** Syncing cycle spend downward (e.g., local recorded `25.0`, company invoice shows `0.0` or `10.0`) must clamp effective cycle spend at `>= 0.0` without altering the short-term sliding window spend, while rejecting `NaN`/`Infinity`/negative targets (tested in Task 3).
4. **Self-deadlock when blocked at 100% in interactive TUI:** When `input` blocks user prompts at 100%, slash commands (`/budget window 90`, `/budget off`, `/model`) and `!` shell shorthand must never be intercepted or blocked, and `/tree` navigation without LLM summarization (`user_wants_summary == false`) must remain allowed (tested in Task 4).
5. **Dual-mode provider (`anthropic`) switching between OAuth and API key + `GuestOncall` privacy leak:** An OAuth-authenticated `anthropic` call must not consume or be blocked by `global`, whereas switching `auth.json` to `api_key` immediately subjects `anthropic` to `global`; in `pi-daemon`, a `GuestOncall` budget block must never include dollar figures in the group message (tested in Tasks 3 & 5).

---

## File Structure

- **Modify (generic TUI status bridge):**
  - `apps/pi-cli/src/tui/extensions/bridge.rs` — Add `SurfaceRequest::Status { key: String, text: Option<String> }` and implement `PluginUiBridge::notification` on `PluginUiService`.
  - `apps/pi-cli/src/tui/extensions/surface/mod.rs` — Maintain `host_statuses: BTreeMap<String, String>` on `ExtensionSurface`, handle `SurfaceRequest::Status`, and merge with JS `_statuses` in `extension_statuses()`.
- **Create (`plugins/features/pi-plugin-budget`):**
  - `plugins/features/pi-plugin-budget/Cargo.toml` — Crate manifest (`default = []`, `sqlite = ["dep:rusqlite"]`, `native = ["pi-plugin/native", "sqlite"]`, `[[example]] budget-cdylib`).
  - `plugins/features/pi-plugin-budget/src/lib.rs` — Public exports and `BUDGET_PLUGIN_ID = "pi-plugin-budget"`.
  - `plugins/features/pi-plugin-budget/src/clock.rs` — `Clock` trait, `SystemClock`, and deterministic `ManualClock`.
  - `plugins/features/pi-plugin-budget/src/config.rs` — `BudgetConfig`, `BudgetRule`, `WindowRule`, `WindowDuration`, `UnpricedPolicy`, JSON parsing/validation, `BudgetConfigStore` trait, `InMemoryBudgetConfigStore`, and (`#[cfg(feature = "sqlite")]`) mtime-cached atomic `0600` `FileBudgetConfigStore`.
  - `plugins/features/pi-plugin-budget/src/window.rs` — Date-only (`YYYY-MM-DD` double-inclusive) and RFC3339 parsing, timezone resolution, calendar-month vs fixed-span `autoRenew` math, and `[max(cycle_start, min(now, cycle_end) - len), min(now, cycle_end)]` sliding window clamping.
  - `plugins/features/pi-plugin-budget/src/store.rs` — `SpendEvent`, `CalibrationEntry`, `SpendBreakdown`, `AlertKind`, `BudgetStore` trait, `InMemoryBudgetStore`, and (`#[cfg(feature = "sqlite")]`) `SqliteBudgetStore` WAL implementation.
  - `plugins/features/pi-plugin-budget/src/subscription.rs` — `SubscriptionClassifier` trait/closure wrapper, static flat-rate check, and (`#[cfg(feature = "sqlite")]`) mtime-cached `<agent_dir>/auth.json` OAuth detector.
  - `plugins/features/pi-plugin-budget/src/service.rs` — `BudgetService`, `BudgetAlert`, `BudgetAlertSink`, pre-flight evaluation (`CheckRequest` -> `Ok(()) | Err(BudgetRejection)`), post-flight settlement, `warnAt` & `unpricedModels` latching, calibration calculation, and status snapshot formatting.
  - `plugins/features/pi-plugin-budget/src/command.rs` — `/budget` `pi_plugin::Command` parser, mutation handlers, and status table formatter.
  - `plugins/features/pi-plugin-budget/src/plugin.rs` — `BudgetPlugin` (`#[pi_plugin::plugin] impl Plugin`) implementing all 9 ABI 45 callbacks + `Plugin::prepare` for `Environment` `"pi-rs.agent-dir"` loading.
  - `plugins/features/pi-plugin-budget/examples/budget_cdylib.rs` — `#[pi_plugin::native_plugin(factory, id = "pi-plugin-budget")]` standalone `cdylib` target.
- **Modify (workspace & Coding host wiring):**
  - `Cargo.toml` — Add `"plugins/features/pi-plugin-budget"` to `[workspace].members`.
  - `domains/coding/Cargo.toml` — Depend on `pi-plugin-budget = { path = "../../plugins/features/pi-plugin-budget", features = ["sqlite"] }`.
  - `domains/coding/src/generation/mod.rs` & `domains/coding/src/generation/composition.rs` — Hold shared `BudgetService` on `ProductSessionFactory` (with optional `BudgetAlertSink` & origin override) and register `BudgetPlugin` unless overridden by a loaded native plugin with ID `"pi-plugin-budget"`.
  - `domains/coding/src/daemon_host/mod.rs` — Configure `ProductSessionFactory` with `origin = "daemon"` and a `BudgetAlertSink` routing deduplicated `OutboundLevel::Digest` alerts to `OutboxTarget::DefaultOwner` and sanitizing `AccessProfile::GuestOncall` group budget rejections.
  - `domains/coding/tests/integration/budget_gate.rs` (wired into `domains/coding/tests/integration.rs`) — End-to-end Coding + subagent + compaction + daemon tests.
  - `docs/architecture.md` — Document `pi-plugin-budget` and `apps/pi-cli` `UiNotification::Status` bridge.

---

### Task 1: Generic `UiNotification::Status` Bridge in `apps/pi-cli` TUI

**Files:**
- Modify: `apps/pi-cli/src/tui/extensions/bridge.rs:6-68`
- Modify: `apps/pi-cli/src/tui/extensions/surface/mod.rs:25-36,84-125,465-480`

**Interfaces:**
- Consumes: `pi_plugin::UiNotification::{Notify, Status}`, `pi_session::PluginUiBridge`
- Produces: `PluginUiService::notification(&self, notification: UiNotification) -> Result<bool, String>` forwarding `UiNotification::Status { key, text }` into `ExtensionSurface::extension_statuses(&self) -> Vec<(String, String)>`

- [ ] **Step 1: Run GitNexus impact check on `PluginUiService` and `extension_statuses`**

Run:
```bash
node .gitnexus/run.cjs impact "extension_statuses" --direction upstream --repo .
```

- [ ] **Step 2: Write failing unit tests in `apps/pi-cli/src/tui/extensions/surface/mod.rs` (`mod tests`)**

```rust
#[test]
fn host_status_notifications_set_update_clear_and_coexist_with_js_statuses() {
    let mut surface = ExtensionSurface::default();
    let snapshot = UiSurfaceSnapshot::default();

    let first = surface.handle_request_tracked(
        SurfaceRequest::Status {
            key: "budget".into(),
            text: Some("budget 7d $12.4/$30\n· $82.4/$200".into()),
        },
        &snapshot,
    );
    assert!(first.visual_dirty);
    assert!(!first.snapshot_dirty);
    assert_eq!(
        surface.extension_statuses(),
        vec![("budget".into(), "budget 7d $12.4/$30 · $82.4/$200".into())]
    );

    // Identical sanitized update does not mark visual_dirty.
    let same = surface.handle_request_tracked(
        SurfaceRequest::Status {
            key: "budget".into(),
            text: Some("budget 7d $12.4/$30 · $82.4/$200".into()),
        },
        &snapshot,
    );
    assert!(!same.visual_dirty);

    // Clearing with None or whitespace-only removes the entry.
    let cleared = surface.handle_request_tracked(
        SurfaceRequest::Status {
            key: "budget".into(),
            text: None,
        },
        &snapshot,
    );
    assert!(cleared.visual_dirty);
    assert!(surface.extension_statuses().is_empty());
}
```

And in `apps/pi-cli/src/tui/extensions/bridge.rs` (`mod tests`):
```rust
#[test]
fn status_notification_forwards_to_surface_receiver() {
    let (ui, mut receiver) = PluginUiService::channel();
    assert_eq!(
        ui.notification(pi_plugin::UiNotification::Status {
            key: "alpha".into(),
            text: Some("ok".into()),
        }),
        Ok(true)
    );
    assert!(matches!(
        receiver.try_recv(),
        Some(SurfaceRequest::Status { key, text: Some(text) }) if key == "alpha" && text == "ok"
    ));
}
```

- [ ] **Step 3: Run tests to verify they fail**

Run: `cargo test -p pi-cli host_status_notifications_set_update_clear -- --nocapture`
Expected: FAIL to compile (`SurfaceRequest::Status` does not exist).

- [ ] **Step 4: Implement `SurfaceRequest::Status` and `ExtensionSurface::host_statuses`**

1. In `apps/pi-cli/src/tui/extensions/bridge.rs`:
   - Add `Status { key: String, text: Option<String> }` to `SurfaceRequest`.
   - Implement `fn notification(&self, notification: pi_plugin::UiNotification) -> Result<bool, String>` on `PluginUiService`: match `UiNotification::Status { key, text }` -> `self.surfaces.send(SurfaceRequest::Status { key, text }).map(|()| true).map_err(|_| "extension UI closed".into())`; delegate `UiNotification::Notify { message, level }` to `self.notify(level.unwrap_or(pi_plugin::NoticeLevel::Info), message)`; return `Ok(false)` for other variants.
2. In `apps/pi-cli/src/tui/extensions/surface/mod.rs`:
   - Add `host_statuses: std::collections::BTreeMap<String, String>` to `ExtensionSurface`.
   - Handle `SurfaceRequest::Status { key, text }` in `handle_request_tracked`: normalize whitespace (`split_whitespace().collect::<Vec<_>>().join(" ")`); if non-empty, insert/compare for `changed`; if `None` or empty after trimming, remove key and set `changed = prev.is_some()`; return `SurfaceRequestOutcome { effect: None, visual_dirty: changed, snapshot_dirty: false }`.
   - In `extension_statuses(&self)`, push all `(k.clone(), v.clone())` from `self.host_statuses` alongside the existing `_statuses` region loop.

- [ ] **Step 5: Run tests to verify they pass**

Run: `cargo test -p pi-cli tui::extensions`
Expected: PASS.

- [ ] **Step 6: Check graph changes and commit**

```bash
node .gitnexus/run.cjs detect-changes --scope all --repo .
git add apps/pi-cli/src/tui/extensions/bridge.rs apps/pi-cli/src/tui/extensions/surface/mod.rs
git commit -m "feat(cli): wire generic UiNotification::Status into TUI extension surface"
```

---

### Task 2: `pi-plugin-budget` Scaffold, Config Schema, Cycle Rollover & Sliding Window Engine

**Files:**
- Modify: `Cargo.toml:35-44`
- Create: `plugins/features/pi-plugin-budget/Cargo.toml`
- Create: `plugins/features/pi-plugin-budget/src/lib.rs`
- Create: `plugins/features/pi-plugin-budget/src/clock.rs`
- Create: `plugins/features/pi-plugin-budget/src/config.rs`
- Create: `plugins/features/pi-plugin-budget/src/window.rs`

**Interfaces:**
- Produces:
  - `pub const BUDGET_PLUGIN_ID: &str = "pi-plugin-budget";`
  - `pub trait Clock: Send + Sync { fn now_ms(&self) -> i64; }` + `SystemClock` + `ManualClock::new(initial_ms: i64)`
  - `BudgetConfig { pub enabled: bool, pub warn_at: f64, pub timezone: Option<String>, pub unpriced_models: UnpricedPolicy, pub global: Option<BudgetRule>, pub providers: BTreeMap<String, BudgetRule> }`
  - `BudgetRule { pub start: String, pub end: String, pub auto_renew: bool, pub limit_usd: f64, pub window: Option<WindowRule> }`
  - `WindowRule { pub length: WindowDuration, pub limit_usd: f64 }`
  - `WindowDuration::parse(raw: &str) -> Result<Self, String>` (`"<N>h"` | `"<N>d"`, `ms(&self) -> i64`)
  - `pub enum UnpricedPolicy { Warn, Ignore, Block }`
  - `pub enum ResolvedCycle { Scheduled { starts_at_ms: i64, start_label: String }, Active(ActiveCycle), Expired { ended_label: String } }`
  - `pub struct ActiveCycle { pub start_ms: i64, pub end_exclusive_ms: i64, pub start_label: String, pub end_label: String, pub window_bounds: Option<(i64, i64)> }`
  - `pub fn resolve_rule_cycle(rule: &BudgetRule, tz: chrono_tz::Tz, now_ms: i64) -> Result<ResolvedCycle, String>` ( plus local-offset fallback when `timezone` is `None`)

- [ ] **Step 1: Scaffold crate and write failing cycle/window/config unit tests**

Create `plugins/features/pi-plugin-budget/Cargo.toml` (`#![forbid(unsafe_code)]` in `src/lib.rs`, dependencies: `async-trait`, `chrono = "0.4.45"`, `chrono-tz = "0.10.4"`, `pi-core`, `pi-plugin`, `serde`, `serde_json`, `thiserror`, optional `rusqlite = { version = "0.40.2", features = ["bundled"], optional = true }`, features `default = []`, `sqlite = ["dep:rusqlite"]`, `native = ["pi-plugin/native", "sqlite"]`) and add to root `Cargo.toml`.

Write tests in `src/window.rs` and `src/config.rs` pinning:
1. `date_only_double_inclusive_converts_to_half_open_midnight`: `"2026-12-01"`..`"2026-12-31"` in `"Asia/Shanghai"` -> `start_ms` = `2026-12-01T00:00:00+08:00`, `end_exclusive_ms` = `2027-01-01T00:00:00+08:00`, includes `2026-12-31T23:59:59.999+08:00`.
2. `sliding_window_clamps_to_cycle_start_so_prior_cycle_spend_never_bleeds`: at `2026-12-03T12:00:00+08:00` with `7d` window, `win_start_ms == cycle.start_ms` (`2026-12-01T00:00:00+08:00`), NOT `2026-11-26`.
3. `calendar_month_autorenew_preserves_31st_anchor_across_february`: anchor `"2027-01-01"`..`"2027-01-31"` (or `"2027-01-31"`..`"2027-02-27"`): Feb 2027 ends `2027-02-28` (`end_exclusive` = `2027-03-01T00:00`), and March 2027 covers `2027-03-01`..`2027-03-31` (`end_exclusive` = `2027-04-01T00:00`), NOT stuck at March 28; leap year Feb 2028 includes `2028-02-29`.
4. `dst_transition_keeps_local_midnight_on_day_span_rollover`: `"2026-03-05"`..`"2026-03-11"` (`7d`) in `"America/New_York"` rolls over across `2026-03-08` spring-forward so next cycle starts at `2026-03-12T00:00:00-04:00` (`00:00` local, not `01:00`).
5. `one_shot_autorenew_false_fails_closed_as_expired_and_before_start_is_scheduled`: `auto_renew: false` returns `ResolvedCycle::Expired` at `end_exclusive_ms` and `ResolvedCycle::Scheduled` before `start_ms`.
6. `config_validation_rejects_inverted_dates_invalid_warn_at_and_negative_limits`: `start = "2026-12-31", end = "2026-12-01"`, `warnAt = 0.0`, `warnAt = 1.5`, `limitUsd = -1.0`, `window.length = "0d"` all return descriptive `Err`.

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test -p pi-plugin-budget`
Expected: FAIL (unimplemented stubs / compile failure).

- [ ] **Step 3: Implement `clock.rs`, `config.rs` (pure model & validation), and `window.rs`**

Key algorithm rules in `window.rs`:
- Detect calendar-month anchor on date-only `(start_date, end_date)` when `end_plus_one == add_months_clamped(start_date, 1)`. Under `auto_renew: true`, find integer `k >= 0` such that `cycle_start = add_months_clamped(start_date, k)` and `cycle_end_excl = add_months_clamped(start_date, k + 1)` bracket `now_local_date` (always indexing from original `start_date` so day `31` never drifts after February).
- For non-monthly date-only spans, `span_days = (end_date - start_date).num_days() + 1`; advance by `k * span_days` calendar days in the target timezone before resolving local midnight (`earliest()` on ambiguous/skipped DST local midnight).
- When `timezone` is `None`, use `chrono::Local` in the same local-date calendar math.

- [ ] **Step 4: Run tests to verify they pass**

Run: `cargo test -p pi-plugin-budget`
Expected: PASS.

- [ ] **Step 5: Check graph changes and commit**

```bash
node .gitnexus/run.cjs detect-changes --scope all --repo .
git add Cargo.toml Cargo.lock plugins/features/pi-plugin-budget
git commit -m "feat(budget): add pi-plugin-budget config schema and cycle/window engine"
```

---

### Task 3: SQLite WAL Ledger, Fail-Closed File Config Store & OAuth Subscription Classifier

**Files:**
- Modify: `plugins/features/pi-plugin-budget/src/config.rs` (add `BudgetConfigStore`, `InMemoryBudgetConfigStore`, and `#[cfg(feature = "sqlite")] FileBudgetConfigStore`)
- Create: `plugins/features/pi-plugin-budget/src/store.rs`
- Create: `plugins/features/pi-plugin-budget/src/subscription.rs`
- Modify: `plugins/features/pi-plugin-budget/src/lib.rs`

**Interfaces:**
- Consumes: `BudgetConfig`, `Clock` from Task 2
- Produces:
  - `pub enum ConfigLoadState { Inactive, Active { config: BudgetConfig, stale_warning: Option<String> }, FailedStartup(String) }`
  - `pub trait BudgetConfigStore: Send + Sync { fn load(&self) -> ConfigLoadState; fn update(&self, mutate: &mut dyn FnMut(&mut BudgetConfig) -> Result<(), String>) -> Result<BudgetConfig, String>; }`
  - `InMemoryBudgetConfigStore` and (`#[cfg(feature = "sqlite")]`) `FileBudgetConfigStore::new(path: PathBuf)`
  - `SpendEvent`, `CalibrationEntry`, `ProviderOriginBreakdown`, `AlertKind` (`WarnCycle | WarnWindow | BlockedCycle | BlockedWindow | Expired`)
  - `pub trait BudgetStore: Send + Sync`:
    - `fn record_spend(&self, event: &SpendEvent) -> Result<(), String>;`
    - `fn sum_spend(&self, provider: Option<&str>, start_ms: i64, end_exclusive_ms: i64) -> Result<f64, String>;` (`provider == None` filters `is_subscription == false`; `provider == Some(id)` includes all rows for `id`)
    - `fn record_calibration(&self, entry: &CalibrationEntry) -> Result<(), String>;`
    - `fn sum_calibrations(&self, scope_key: &str, cycle_start_ms: i64) -> Result<f64, String>;`
    - `fn breakdown(&self, start_ms: i64, end_exclusive_ms: i64) -> Result<Vec<ProviderOriginBreakdown>, String>;`
    - `fn try_fire_alert_latch(&self, scope_key: &str, cycle_start_ms: i64, kind: AlertKind, now_ms: i64, limit_usd: f64) -> Result<bool, String>;`
    - `fn clear_alert_latches_below(&self, scope_key: &str, cycle_start_ms: i64, kind: AlertKind, current_spend: f64, threshold_usd: f64) -> Result<(), String>;`
  - `InMemoryBudgetStore` and (`#[cfg(feature = "sqlite")]`) `SqliteBudgetStore::open(path: impl Into<PathBuf>) -> Result<Self, String>` + `FailingBudgetStore` (for degraded fail-closed state)
  - `pub trait SubscriptionClassifier: Send + Sync { fn is_subscription(&self, provider_id: &str) -> bool; }` + `StaticSubscriptionClassifier` + (`#[cfg(feature = "sqlite")]`) `AgentDirSubscriptionClassifier::new(agent_dir: PathBuf)`

- [ ] **Step 1: Write failing tests for stores, fail-closed config transitions, calibration clamping, subscription filtering, and concurrent WAL writes**

Add unit tests in `src/store.rs`, `src/config.rs`, and `src/subscription.rs` (run under `--features sqlite`):
1. `sqlite_store_separates_subscription_from_global_but_counts_explicit_provider`: record `is_subscription = true` (`$5.0` on `"anthropic"`) and `is_subscription = false` (`$12.0` on `"openai"`): `sum_spend(None, ..) == 12.0`, `sum_spend(Some("anthropic"), ..) == 5.0`, Unix file mode on `budget.db` is `0o600`.
2. `downward_calibration_clamps_cycle_total_at_zero_and_leaves_window_sum_unchanged`: spend `$25.0`, record calibration `delta_usd = -30.0` -> `(spend + cal).max(0.0) == 0.0`, while `sum_spend` for window remains `25.0`.
3. `concurrent_sqlite_connections_debit_without_lost_updates`: spawn 8 threads across 2 `SqliteBudgetStore::open` handles each recording 25 `$0.10` events -> total `sum_spend == 20.0`.
4. `file_config_store_startup_malformed_fails_closed_while_midsession_corruption_retains_last_valid`:
   - Write invalid JSON `"{oops"` before `FileBudgetConfigStore::new` -> `load()` returns `ConfigLoadState::FailedStartup(...)`.
   - Start with valid `limitUsd: 200.0`, then overwrite file with `"{oops"` (updating mtime/len) -> `load()` returns `ConfigLoadState::Active { config: (limitUsd 200.0), stale_warning: Some(...) }`.
   - Absent `budget.json` -> `ConfigLoadState::Inactive`.
5. `agent_dir_subscription_classifier_detects_static_and_dynamic_oauth_transitions`: `"github-copilot"` -> `true`; `"anthropic"` with `auth.json` `{"anthropic":{"type":"oauth","access":"tok"}}` -> `true`; overwrite `auth.json` with `{"anthropic":{"type":"api_key","key":"sk-..."}}` -> `false`.
6. `alert_latch_deduplicates_across_reopen_and_rearms_when_limit_raised`: `try_fire_alert_latch` returns `true` first time, `false` after reopening `budget.db`, and `true` again after `clear_alert_latches_below` when limit is raised above spend.

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test -p pi-plugin-budget --features sqlite`
Expected: FAIL.

- [ ] **Step 3: Implement `store.rs`, `FileBudgetConfigStore`, and `subscription.rs`**

Key implementation details:
- `SqliteBudgetStore`: create parent directory if missing, open `rusqlite::Connection`, set Unix permissions `0o600` on the database file, execute `PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL; PRAGMA busy_timeout = 5000;`, create tables `schema_meta`, `spend_events`, `calibrations`, `alert_latches` verbatim from Spec §5.4, wrap mutating transactions in `BEGIN IMMEDIATE ... COMMIT`.
- `FileBudgetConfigStore::update`: acquire sibling lock or atomic temp-file in `<agent_dir>` with `0o600` permissions, validate new `BudgetConfig` before `fs::rename`, and refresh cached `(mtime, len, ConfigLoadState)`. Reject `NaN` / infinite floats during validation.
- `AgentDirSubscriptionClassifier`: match `["github-copilot", "openai-codex", "kimi-coding", "anthropic-oauth"]` first; otherwise stat `<agent_dir>/auth.json`, parse only `{ [provider]: { "type": String, "access"?: String, "token"?: String } }` (discarding token values immediately, caching `HashSet<String>` of active OAuth providers keyed by `(mtime, len)`).

- [ ] **Step 4: Run default (zero-disk) and `sqlite` feature tests**

Run: `cargo test -p pi-plugin-budget && cargo test -p pi-plugin-budget --features sqlite`
Expected: PASS on both.

- [ ] **Step 5: Check graph changes and commit**

```bash
node .gitnexus/run.cjs detect-changes --scope all --repo .
git add plugins/features/pi-plugin-budget
git commit -m "feat(budget): implement SQLite WAL ledger, fail-closed config store, and OAuth classifier"
```

---

### Task 4: `BudgetService`, `/budget` Command, ABI 45 `BudgetPlugin` & `cdylib` Target

**Files:**
- Create: `plugins/features/pi-plugin-budget/src/service.rs`
- Create: `plugins/features/pi-plugin-budget/src/command.rs`
- Create: `plugins/features/pi-plugin-budget/src/plugin.rs`
- Create: `plugins/features/pi-plugin-budget/examples/budget_cdylib.rs`
- Modify: `plugins/features/pi-plugin-budget/src/lib.rs`

**Interfaces:**
- Consumes: `Clock`, `BudgetConfigStore`, `BudgetStore`, `SubscriptionClassifier`, `resolve_rule_cycle` from Tasks 2 & 3
- Produces:
  - `pub struct BudgetAlert { pub scope_key: String, pub kind: AlertKind, pub owner_message: String, pub guest_sanitized_message: String }`
  - `pub type BudgetAlertSink = Arc<dyn Fn(BudgetAlert) + Send + Sync>;`
  - `pub struct BudgetService` with constructors:
    - `BudgetService::new(config_store: Arc<dyn BudgetConfigStore>, ledger_store: Result<Arc<dyn BudgetStore>, String>, clock: Arc<dyn Clock>, subscriptions: Arc<dyn SubscriptionClassifier>) -> Arc<Self>`
    - `#[cfg(feature = "sqlite")] BudgetService::from_agent_dir(agent_dir: impl Into<PathBuf>) -> Arc<Self>` (opens `budget.db` lazily when config becomes active or `/budget` queries it; stores open errors to fail closed when active)
    - `pub fn with_alert_sink(self: &Arc<Self>, sink: BudgetAlertSink) -> Arc<Self>`
  - `pub struct BudgetPlugin`:
    - `BudgetPlugin::new(service: Arc<BudgetService>) -> Self`
    - `pub fn with_origin_override(self, origin: impl Into<String>) -> Self`
    - `#[pi_plugin::plugin] impl Plugin for BudgetPlugin` (`Options = BudgetPluginOptions`, implementing `prepare`, `id`, `register`, `session_start`, `input`, `turn_start`, `turn_end`, `message_end`, `session_before_compact`, `session_compact`, `session_before_tree`, `session_tree`)

- [ ] **Step 1: Write failing unit & runtime-hook tests for `BudgetService`, `/budget`, and `BudgetPlugin`**

Write tests in `src/service.rs`, `src/command.rs`, and `src/plugin.rs` covering:
1. `strictest_rule_wins_when_window_limit_exceeds_remaining_cycle_budget`: cycle `$200` (`$170` spent -> `$30` left), `7d` window raised to `$90` (`$10` spent) -> effective remaining is `$30.00`, and spending `$30.01` blocks with cycle breach reason.
2. `unpriced_models_warn_once_per_session_and_block_mode_rejects_zero_or_unlisted_models`: under `"warn"`, two `$0` responses on `"custom-gw/qwen"` with `total_tokens = 500` emit 1 warning; `total_from_provider = Some(true)` with `$0` emits 0 warnings; under `"block"`, both `model_cost == None` and zero-rate `ModelCost` reject pre-flight.
3. `tui_input_blocks_prompts_at_100_percent_but_allows_slash_commands_and_shell_shorthand`: when blocked at 100%, `input("hello")` in `PresentationMode::Tui` returns `InputPatch::Handled`; `input("/budget window 90")` and `input("!git status")` return `InputPatch::Continue`; after executing `/budget window 90`, `input("hello")` returns `InputPatch::Continue`.
4. `turn_start_aborts_before_provider_stream_and_message_end_patches_exact_budget_reason`: run `BudgetPlugin` against `PiRuntime` / `AgentSession` with a scripted provider that panics if `stream` is called when already at 100% -> provider `stream` is never called, session stops without retry, and last `AssistantMessage` has `stop_reason == StopReason::Aborted` and `error_message` containing `"Budget limit reached"`.
5. `multi_turn_tool_loop_stops_at_turn_end_after_crossing_limit_without_dangling_tool_call`: Turn 1 emits tool call + `$31` cost (crossing `$30` window) -> tool executes and `ToolResult` is persisted -> `turn_end` returns `continue_run: Some(false)` -> Turn 2 LLM call never fires, transcript has paired `ToolCall` + `ToolResult`.
6. `compaction_and_tree_summary_are_gated_while_plain_tree_navigation_is_allowed`: at 100%, `session_before_compact` returns `cancel: true`; `session_before_tree` with `user_wants_summary = true` returns `cancel: true`, while `user_wants_summary = false` returns `Ok(None)` (allowed).
7. `footer_status_emits_only_in_tui_mode_and_stays_silent_in_rpc_and_print`: verify `UiNotification::Status` is sent only when `presentation_mode() == PresentationMode::Tui`.

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test -p pi-plugin-budget --features sqlite`
Expected: FAIL.

- [ ] **Step 3: Implement `service.rs`, `command.rs`, `plugin.rs`, and `examples/budget_cdylib.rs`**

Key details:
- `/budget` subcommands in `command.rs` (exact syntax from Spec §5.5):
  - `/budget` (or `/budget status`)
  - `/budget set <usd> --from <YYYY-MM-DD> --to <YYYY-MM-DD> [--window <dur>:<usd>] [--no-renew] [--provider <id>]`
  - `/budget window <usd> [--length <dur>] [--provider <id>]` and `/budget window off [--provider <id>]`
  - `/budget limit <usd> [--provider <id>]`
  - `/budget sync <usd> [--provider <id>]` (rejects negative/NaN/infinite `<usd>`)
  - `/budget on` and `/budget off`
  Deliver command feedback via `context.ui.notify(NoticeLevel::Info, output)` (falling back to `NoticeLevel::Error` on invalid arguments) and refresh TUI footer status immediately (`budget <win_len> $<w_spent>/$<w_lim> · $<c_spent>/$<c_lim>`, prefixed with `[!] ` at `>= warnAt` and `[BLOCKED] ` at `>= 1.0`; `None` when disabled/inactive).
- In `plugin.rs`, implement `Plugin::prepare(context: &PrepareContext, options: BudgetPluginOptions)` reading `"pi-rs.agent-dir"` from `context.env().metadata::<String>("pi-rs.agent-dir")` when `#[cfg(feature = "sqlite")]` is enabled, returning `Ok(None)` cleanly if no `agent_dir` is present in a pure diskless environment.
- Create `examples/budget_cdylib.rs` wrapping `BudgetPlugin` with `#[pi_plugin::native_plugin(factory, id = "pi-plugin-budget")]` (delegating all implemented hooks, mirroring `plugins/channels/pi-plugin-feishu/examples/feishu_cdylib.rs`).

- [ ] **Step 4: Run unit tests and verify standalone `cdylib` compilation**

Run:
```bash
cargo test -p pi-plugin-budget --all-features
cargo check -p pi-plugin-budget --features native --example budget-cdylib
```
Expected: PASS and clean compile.

- [ ] **Step 5: Check graph changes and commit**

```bash
node .gitnexus/run.cjs detect-changes --scope all --repo .
git add plugins/features/pi-plugin-budget
git commit -m "feat(budget): implement BudgetService, /budget command, ABI 45 plugin, and cdylib target"
```

---

### Task 5: `domains/coding` & `pi-daemon` Wiring, E2E Integration Suite, and Architecture Docs

**Files:**
- Modify: `domains/coding/Cargo.toml`
- Modify: `domains/coding/src/generation/mod.rs`
- Modify: `domains/coding/src/generation/composition.rs`
- Modify: `domains/coding/src/daemon_host/mod.rs`
- Modify: `domains/coding/tests/integration.rs`
- Create: `domains/coding/tests/integration/budget_gate.rs`
- Modify: `docs/architecture.md`

**Interfaces:**
- Consumes: `BudgetService`, `BudgetPlugin`, `BudgetAlert`, `AlertKind`, `BUDGET_PLUGIN_ID` from Task 4; `DurableOutbox`, `OutboxEnqueueRequest`, `OutboxTarget`, `OutboundLevel`, `AccessProfile` in `domains/coding/src/daemon_host/mod.rs`
- Produces:
  - `ProductSessionFactory::with_budget_service(mut self, service: Arc<BudgetService>) -> Self` and `with_budget_origin_override(mut self, origin: impl Into<String>) -> Self`
  - Automatic `BudgetService::from_agent_dir(&config.agent_dir)` default on `ProductSessionFactory` (shared across reloads and isolated subagent child sessions!)
  - `daemon_host` `BudgetAlertSink` routing deduplicated `OutboundLevel::Digest` owner alerts and sanitized `GuestOncall` group replies

- [ ] **Step 1: Run GitNexus impact check on `ProductSessionFactory::new` and `build_daemon_session_manager`**

Run:
```bash
node .gitnexus/run.cjs impact "ProductSessionFactory" --direction upstream --repo .
node .gitnexus/run.cjs impact "build_daemon_session_manager" --direction upstream --repo .
```

- [ ] **Step 2: Write failing end-to-end integration tests in `domains/coding/tests/integration/budget_gate.rs`**

Cover 5 end-to-end product scenarios using deterministic scripted providers and `TempDir` `agent_dir`:
1. `subagent_and_parent_share_sqlite_budget_and_block_on_next_turn`: configure `$1.00` `7d` window in `<agent_dir>/budget.json`; parent spawns a subagent costing `$0.65`, parent turn costs `$0.40` (`total = $1.05`) -> next turn in both child and parent is blocked before calling provider, and `budget.db` records `"user"` and `"subagent"` origins.
2. `live_slash_budget_command_unlocks_blocked_session_without_reload`: hit `$1.00` cap, run `/budget window 5.0` inside the live session without calling `reload()`, verify the next prompt succeeds immediately.
3. `compaction_is_cancelled_when_budget_exhausted_and_debited_when_allowed`: verify manual `compact()` fails/cancels without hitting provider when at 100%, and debits `origin = "compaction"` into `budget.db` when under budget.
4. `daemon_budget_breach_sends_deduplicated_owner_digest_and_never_retries`: run two consecutive scheduled/inbox claims on `CodingDaemonSessionRunner` after hitting cap -> provider receives 0 calls, `DurableOutbox` contains exactly 1 `OutboundLevel::Digest` alert to `OutboxTarget::DefaultOwner` (second tick deduplicated by `alert_latches`).
5. `daemon_guest_oncall_breach_sanitizes_group_reply_and_keeps_dollars_private_to_owner`: trigger a `GuestOncall` group claim when `<agent_dir>/budget.json` cap (`$200.00`) is exhausted -> group thread message contains `"Service budget limit reached; the administrator has been notified."` and contains neither `"200"` nor `"$"`, while `OutboxTarget::DefaultOwner` receives the detailed dollar breakdown.

- [ ] **Step 3: Run integration tests to verify they fail**

Run: `cargo test -p pi-coding --test integration budget_gate`
Expected: FAIL.

- [ ] **Step 4: Wire `BudgetPlugin` in `ProductSessionFactory` and `daemon_host`, and update `docs/architecture.md`**

1. In `domains/coding/src/generation/mod.rs` & `composition.rs`:
   - Initialize `budget_service: BudgetService::from_agent_dir(&config.agent_dir)` on `ProductSessionFactory::new`, with builder methods `with_budget_service` and `with_budget_origin_override`.
   - In `composition.rs`, unless `self.native` already loaded `PluginId::new(BUDGET_PLUGIN_ID)`, register `BudgetPlugin::new(Arc::clone(&budget_service))` (applying `origin_override` when set) via `.plugin_factory(...)`.
2. In `domains/coding/src/daemon_host/mod.rs`:
   - Construct `BudgetService::from_agent_dir(&agent_dir).with_alert_sink(...)` where the sink enqueues `OutboundLevel::Digest` notifications to `OutboxTarget::DefaultOwner` on `DurableOutbox`.
   - Pass `.with_budget_service(budget_service).with_budget_origin_override("daemon")` into `build_daemon_session_manager`.
   - When `claim.access_profile == AccessProfile::GuestOncall` and the run finishes with a budget-blocked `AssistantMessage` (`StopReason::Aborted` whose `error_message` starts with `"Budget "` / matches the budget rejection marker), replace any outbound group reply text with `"Service budget limit reached; the administrator has been notified."` so dollar numbers never reach guest threads.
3. Update `docs/architecture.md` with a concise subsection documenting `pi-plugin-budget` (`<agent_dir>/budget.json`, `<agent_dir>/budget.db`, ABI 45 zero-new-hook enforcement, subscription exclusion) and `apps/pi-cli` `UiNotification::Status` support.

- [ ] **Step 5: Run validation gates (`AGENTS.md` Default + dependency-graph checks)**

Run:
```bash
cargo test -p pi --test dependency_graph
cargo test -p pi-plugin-budget --all-features
cargo test -p pi-coding --test integration budget_gate
cargo test -p pi-cli tui::extensions
cargo clippy -p pi-plugin-budget -p pi-coding -p pi-cli --all-targets -- -D warnings
cargo fmt --all -- --check
git diff --check
```
Expected: ALL PASS with zero warnings.

- [ ] **Step 6: Check graph changes and commit**

```bash
node .gitnexus/run.cjs detect-changes --scope all --repo .
git add domains/coding docs/architecture.md docs/superpowers/specs/2026-12-11-budget-gate-design.md docs/superpowers/plans/2026-12-11-budget-gate.md
git commit -m "feat(coding,daemon): wire pi-plugin-budget across sessions, subagents, and daemon"
```
