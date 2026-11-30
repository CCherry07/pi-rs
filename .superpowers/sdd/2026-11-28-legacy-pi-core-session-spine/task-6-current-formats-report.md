# Task 6 current-format report

## Outcome

C04-05 and C04-06 now execute through the real Legacy Node, Rust standalone, and Rust Node product surfaces. C04-05 covers session creation, resume, both fork cuts, tree navigation, labels, and session naming. C04-06 covers manual and automatic compaction, generated branch summaries, queue ordering, abort retention, retry recovery, and interrupted v4 reduction.

Rust exposes native `navigate_tree` and `set_label` RPC commands. Legacy invokes its current extension command surface. The generic product driver advances causally dependent RPC steps through response and event barriers, consumes matched records, bounds unmatched records and partial text, and retains trailing input-driver failures through child completion.

## Current-format boundary

Legacy fixtures use coding-agent v3 JSONL. Rust standalone and Rust Node fixtures use native pi-rs v4 JSONL. Rust does not import or resume the Legacy fixture.

The semantic projectors compare current product behavior across formats. Generated session paths, metadata-only leaf entries, and endpoint-native entry identifiers are projected to stable behavioral meanings. Context edits, unknown wire extensions, usage, compaction, recovery, navigation, and queue state remain represented in each endpoint's current native format.

## Formal receipts

Both formal runs used Rust commit `bcb0dccae08e1edb10d6792ec9ba595872038b64` and the pinned Legacy oracle commit `2126569de40d5595dd3f41f7af126001f04c1de0`.

- C04-05 produced 21 dual-product receipts, with 21 `D` and zero `Failed` or `Blocked`, under `.eval/project-checks/legacy-pi-core/session-spine-c04-05-current-formats`.
- C04-06 produced 18 dual-product receipts, with 18 `D` and zero `Failed` or `Blocked`, under `.eval/project-checks/legacy-pi-core/session-spine-c04-06-current-formats`.

The formal runner verified clean source provenance and these artifacts.

```text
target/debug/pi
packages/pi/dist/bin/pi.js
packages/pi/pi-napi.darwin-arm64.node
legacy/pi/packages/coding-agent/dist/bundle/cli.js
```

## Verification

The final JavaScript inputs passed these suites.

```text
node --test conformance/legacy-pi-core/test/C04-navigation-recovery.test.mjs
13 passed

node --test conformance/legacy-pi-core/test/sandbox-process.test.mjs
22 passed

node --test conformance/legacy-pi-core/test/product-driver.test.mjs
161 passed

node --test conformance/legacy-pi-core/test/manifest.test.mjs
19 passed
```

The Rust inputs passed the complete `pi-session` and `pi-rpc` package tests, targeted `pi-rpc` Clippy, workspace Clippy, Rust formatting, and whitespace checks.

```text
cargo test -p pi-session
cargo test -p pi-rpc
cargo clippy -p pi-rpc --all-targets -- -D warnings
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all -- --check
git diff --check
```

The unfiltered workspace test gate reaches the unchanged integration case `codemode::depth_limit_store_values_survive_selected_branch_reload_and_disk_resume` and aborts with stack overflow and `SIGABRT`. The exact test reproduces the same failure in isolation. The repository records prior occurrences in `docs/mcp-post-auth-gap-matrix.md`.

A workspace run skipping only that exact case completed successfully across every remaining test and documentation test.

```text
cargo test --workspace -- --skip codemode::depth_limit_store_values_survive_selected_branch_reload_and_disk_resume
```

The unfiltered full workspace test gate therefore remains failed on the recorded stack-overflow case.

## GitNexus analysis

Pre-edit impact for the exact C04-05 preparation symbol was low. The C04-05 projector returned `UNKNOWN`, and text search confirmed its dynamic scenario export and focused test callers before editing. A stale-index query for the generic C04-06 preparation name produced an unrelated critical result. Re-indexing resolved the exact `conformance/legacy-pi-core/scenarios/C04-06.mjs:prepareRecovery` symbol with low upstream risk.

Task-level change detection reported medium risk with the C04 navigation execution flow affected. The comparison with `main` reported 69 files, 298 indexed symbols, 600 affected processes, and critical risk across the broader feature branch. Neither result reported partial or truncated analysis. The package tests, filtered workspace run, workspace Clippy, focused driver suites, and 39 formal dual-product receipts cover the changed Task 6 surfaces.
