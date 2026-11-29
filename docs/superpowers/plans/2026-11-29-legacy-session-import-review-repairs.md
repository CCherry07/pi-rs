# Legacy Session Import Task 4 Review Repairs Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Repair the four blocking Task 4 review findings without weakening the v4-only runtime, staged rollback, or exact prepared-store reuse contracts.

**Architecture:** Keep import policy in `history/import.rs`, but make the create-only destination handle the single source for bytes, parsing, writer identity, and staged ownership. Run the fallible publication validation after complete candidate preparation and before old-session shutdown as the replacement transaction's last fallible step. Preserve each legacy `usage` node in the imported tree while also emitting a v4 lane usage-adjustment record. Rollback uses a fixed-length opaque quarantine basename, retains both identity handles through the final namespace operation, and fails closed on any observed replacement.

**Tech Stack:** Rust 2024, `same-file`, `tempfile`, serde/serde_json, existing `pi-session` journal/replacement APIs, native plugin fingerprint tests.

**Spec:** `docs/superpowers/specs/2026-11-28-legacy-pi-core-scenario-conformance-design.md`; owning plan: `docs/superpowers/plans/2026-11-28-legacy-pi-core-session-spine.md` Task 4.

## Global Constraints

- v4 remains the sole runtime/write schema; v1-v3 are compatibility inputs only.
- Source bytes and permissions never change; existing destinations and unrelated replacements are never removed.
- A failed or cancelled import leaves no file at the requested migrated destination and permanently retires every retained staged writer clone.
- The exact prepared `SessionStore` is reused; no path reopen may replace it during managed replacement.
- History APIs return `HistoryError`; conversion to `SessionError` or plugin errors occurs only at runtime/plugin boundaries.
- Ordinary `switch(path)` and path-based resume behavior remain unchanged.
- Do not modify the protected depth-512 files or `SessionStore::append_entry` correction.
- Run GitNexus impact before symbol edits and complete change analysis before commit.
- Do not commit this fix round until an uninterrupted independent re-review approves it.

## Review Focus

- Destination pathname replacement between byte write and store construction must neither be parsed nor published.
- Destination pathname replacement observed by the pre-transition publication validation must abort replacement and roll back only the owned object.
- A legacy usage entry with a child must remain in the tree while contributing exactly once to v4 usage totals and preserving provider/model/kind/note metadata.
- A valid near-`NAME_MAX` destination basename must roll back cleanly without retaining the requested destination.
- A replacement installed at the private quarantine name before final unlink must survive; cleanup must fail closed rather than deleting it.

---

### Task 1: Bind staged bytes, store writer, and publication to one identity

**Files:**
- Modify: `crates/pi-session/src/history/import.rs`
- Modify: `crates/pi-session/src/history/journal/jsonl.rs`
- Modify: `crates/pi-session/src/history/journal/writer.rs`
- Modify: `crates/pi-plugin/src/plugin/capabilities/session.rs`
- Modify: `crates/pi-session/src/management/replacement.rs`
- Modify: `crates/pi-session/src/management/replacement/tests.rs`
- Modify: `plugins/features/pi-plugin-session-transfer/src/import.rs`
- Modify: `crates/pi-plugin/docs/native.md`
- Modify: `docs/architecture.md`

**Interfaces:**
- Add a crate-private `SessionStore` constructor that consumes the already-created readable/writable `File`, parses from that handle, and initializes `JournalWriter` from that same handle after proving equality with staged ownership.
- Add crate-private staged identity validation that proves guard identity, writer identity, and current destination pathname still agree.
- Add `PreparedSessionSwitch::validate_publication(&self) -> PluginContextResult<()>` with a compatibility-safe default.
- Invoke publication validation after candidate preparation and before old-session shutdown; map failure at the management boundary. This keeps validation failure atomic because shutdown closes the current session through `AgentSessionShutdownGuard`, and activation commits the candidate generation before awaiting `session_start`.

- [x] **Step 1: Add RED identity regressions**

Add focused tests for replacement after bytes are written but before store construction, mismatch between the staged guard and store writer, and replacement at managed publication validation. Assert no commit, no replacement deletion, unchanged active-session publication, a usable current session, and no candidate activation or `session_start`.

- [x] **Step 2: Observe RED**

Run focused import and replacement test filters and record the expected failure against path-based reopen / absent publication validation.

- [x] **Step 3: Implement the handle-owned constructor and publication check**

Open the create-only destination with read+write rights, write/migrate through it, seek/read through it, and transfer it into the writer identity. Do not call `load_file(path)` or create the staged writer identity from a later pathname open. Keep ordinary path-based open unchanged. Validate the publication owner before the irreversible lifecycle sequence, then preserve the successful order `old session_shutdown → new session_start → publish → commit`.

The portable identity boundary ends at that final pre-transition observation. Lifecycle hooks are asynchronous and may execute external code, while POSIX and Windows provide no conditional pathname-to-watch-publication primitive. A process with parent-directory mutation rights can replace the path after validation. The published store retains its exact writer identity, so a later append detects that mismatch and leaves the unrelated replacement untouched.

- [x] **Step 4: Verify focused green**

Run the new filters plus all `pi-session` replacement tests and `pi-plugin-session-transfer` tests.

### Task 2: Make quarantine rollback bounded and fail closed

**Files:**
- Modify: `crates/pi-session/src/history/import.rs`

**Interfaces:**
- `quarantine_path(path)` returns a fixed-length opaque sibling basename independent of `path.file_name()`.
- `QuarantinedDestination` owns the expected/current identity handles through its final remove/restore decision and performs a final identity check inside that operation.

- [x] **Step 1: Add RED rollback regressions**

Add a near-`NAME_MAX` destination test and a deterministic hook at the final quarantine decision that installs an unrelated replacement. Assert the requested destination is released for retry, the unrelated replacement survives byte-for-byte, and no overlong quarantine name is attempted.

- [x] **Step 2: Observe RED**

Run the two filters; the long-name case must expose the existing `ENAMETOOLONG` leak and the race test must expose replacement deletion.

- [x] **Step 3: Implement bounded naming and final identity ownership**

Use only a constant prefix plus UUID/random suffix. Keep both identity handles live across the final namespace operation, recheck at the operation boundary, and restore/fail closed on mismatch. Document that portable POSIX deletion is namespace-based and that the transaction-private unguessable name plus retained-handle check is the supported boundary; do not overclaim an unavailable conditional-unlink primitive.

- [x] **Step 4: Verify focused green**

Run all `history::import` unit tests and `legacy_import` integration tests.

### Task 3: Convert legacy usage into v4 accounting without breaking the tree

**Files:**
- Modify: `crates/pi-session/src/history/import.rs`
- Modify: `crates/pi-session/tests/legacy_import.rs`

**Interfaces:**
- Preserve the original legacy usage node as the existing opaque custom session entry so child/parent references and selected leaf remain valid.
- Emit one additional `SessionMutation::Record` containing `LaneRecordEntry::Usage(UsageRecord)` with `UsageAttribution::Adjustment`.
- Preserve legacy `kind`, `provider`, `model`, and optional `note` in adjustment details; convert token/cost fields through `SessionUsage::from(&Usage)`.

- [x] **Step 1: Add RED usage regression**

Import a v3 fixture containing a usage node followed by a child. Assert tree identity/leaf, one usage record, exact totals, adjustment attribution details, and source immutability.

- [x] **Step 2: Observe RED**

Run the exact integration test; it must fail because the current converter emits only an opaque custom entry and zero accounting records.

- [x] **Step 3: Emit the accounting record**

Allocate a collision-safe record ID and its own monotonically increasing mutation sequence while retaining the original entry mutation and parent mapping.

- [x] **Step 4: Verify focused green**

Run the exact test and the complete `legacy_import` integration suite.

### Task 4: Cross-contract verification and review handoff

**Files:**
- Modify if required: `.github/workflows/ci.yml`
- Modify: `crates/pi-plugin/docs/native.md`
- Modify: `docs/architecture.md`
- Update ignored evidence: `.superpowers/sdd/2026-11-28-legacy-pi-core-foundation/progress.md`

- [x] **Step 1: Run affected-package verification**

```bash
env -u PI_RS_NATIVE_BINDING cargo test --locked -p pi-session
env -u PI_RS_NATIVE_BINDING cargo test --locked -p pi-plugin
env -u PI_RS_NATIVE_BINDING cargo test --locked -p pi-plugin-session-transfer
env -u PI_RS_NATIVE_BINDING cargo test --locked -p pi-plugin-manager --test native_loading --test native_fingerprint
```

- [x] **Step 2: Run static and workspace gates**

```bash
env -u PI_RS_NATIVE_BINDING cargo clippy --locked -p pi-session -p pi-plugin -p pi-plugin-session-transfer --all-targets -- -D warnings
env -u PI_RS_NATIVE_BINDING cargo fmt --all -- --check
env -u PI_RS_NATIVE_BINDING cargo test --workspace --locked
env -u PI_RS_NATIVE_BINDING cargo clippy --workspace --all-targets -- -D warnings
env -u PI_RS_NATIVE_BINDING git diff --check
```

The known protected depth-512 stack overflow may remain the sole workspace-test failure; do not modify or mask it.

- [x] **Step 3: Run complete GitNexus change analysis**

Refresh the index and run `detect-changes --scope all`; partial/truncated output is not clean evidence.

- [x] **Step 4: Independent re-review before commit**

Provide the original four findings, this plan, RED/GREEN evidence, and the complete current diff to a fresh read-only reviewer. Commit only after all four are `ADDRESSED` and no new Critical/Important finding remains.
