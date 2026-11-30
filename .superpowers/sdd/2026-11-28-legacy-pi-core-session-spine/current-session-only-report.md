# Current-format session boundary correction report

## Outcome

Native resume now accepts pi-rs v4 journals and opens the selected path directly. Explicit `/import` accepts a native v4 journal, copies its bytes into an exclusive destination, validates the staged store, publishes it through `PreparedSessionSwitch`, and commits the stage after publication.

The session runtime no longer contains coding-agent v1, v2, or v3 conversion, historical resume routing, migration notices, or observation state used only to retain those notices. The `pi-session` dependency on `time` was removed with the historical converter.

## Transaction boundary

`stage_session_import` owns exclusive destination creation, exact-copy staging, v4 validation, destination identity, shared-writer retirement, and rollback cleanup. `PreparedImport` exposes the exact staged `SessionStore`, performs the final publication identity check through `validate_publication`, and commits after managed replacement publishes the new session.

Preparation failure, validation failure, cancellation, close, and manager shutdown keep the current session active and remove the unpublished destination owned by the stage. Direct resume uses `SessionStore::open_handle` for the selected native v4 path.

## Conformance and documentation

The C04-04 historical migration scenario and its owning test were removed. The manifest, generated schema, manifest tests, scenario tables, plans, and design documents now describe 47 current scenarios. The session architecture, history documentation, session-transfer documentation, and RPC audit describe the native-v4 boundary.

The seven protected Task 6 files remain unchanged. C04-05 and C04-06 product code and fixtures remain at their existing baseline.

## Verification

- `cargo test -p pi-session` passed with 241 unit tests and all integration and documentation tests.
- `cargo test -p pi-plugin-session-transfer` passed with 14 tests.
- `cargo test -p pi-rpc --test commands` passed with 15 tests.
- The conformance manifest test suite passed with 19 tests.
- Targeted Clippy passed for `pi-session`, `pi-plugin-session-transfer`, and `pi-rpc` with warnings denied.
- `cargo clippy --workspace --all-targets -- -D warnings` passed.
- `cargo fmt --all -- --check` and `git diff --check` passed before the report update and are rerun as final pre-commit checks.

`cargo test --workspace --no-fail-fast` completed every workspace target and reported one failed target. The unchanged `pi-coding --test integration` target aborts in `codemode::depth_limit_store_values_survive_selected_branch_reload_and_disk_resume` with the repository's previously documented stack overflow and `SIGABRT`. A focused rerun reproduced the same failure. No task change touches that test or its owning Coding files.

The complete C04 navigation and recovery conformance sweep was attempted. The untouched protected `C04-navigation-recovery.test.mjs` fixture still submits v3 headers, so that sweep fails at the current-v4 boundary. The binding brief excludes the seven Task 6 files from this correction.

## Graph analysis

GitNexus impact analysis was run before production symbol edits. Common-name high-risk matches were resolved with exact caller searches because they referred to unrelated symbols. Change detection reported low risk and no affected execution processes without partial or truncated output. A complete final `detect-changes` run is part of the pre-commit gate.

## Scope integrity

The pre-existing `progress.md` modification is excluded from the commit. The commit contains the current-v4 correction, its focused tests, conformance manifest and documentation updates, and this report.

## Review fix round 1

The `/import` command now requests confirmation before reading or validating the source journal. Confirmed imports perform their only full validation during `stage_session_import` inside `tokio::task::spawn_blocking`, so a large journal cannot synchronously replay on the interactive async caller. Rejected imports leave even an unsupported source unread, unchanged, and unstaged.

GitNexus was refreshed to commit `e70f134d` before the production edit. Impact lookup for `validate_session_import` and `ImportCommand.execute` remained `UNKNOWN`, and exact `rg` searches established that the validation helper had one production caller in `ImportCommand::execute`.

- The focused regression failed before the production change with exit 101 because the v3 source returned an unsupported-format error before confirmation.
- `cargo test -p pi-plugin-session-transfer tests::rejected_import_reaches_confirmation_without_synchronous_validation -- --exact` passed after the change.
- `cargo test -p pi-plugin-session-transfer` passed all 14 unit tests and documentation tests.
- `cargo clippy -p pi-plugin-session-transfer --all-targets -- -D warnings` passed.
- `cargo fmt --all -- --check` passed.
- `git diff --check` passed.

Final GitNexus change detection completed without partial or truncated output and reported `critical` risk with hundreds of affected flows. Its changed production helpers were not indexed as symbols. The result instead attached the unique new test function and the generic `tests` module to unrelated UI, MCP, tool-scheduler, and TypeScript flows. An exact repository search found the test name only at its definition and found no remaining `validate_session_import` reference. The critical graph result remains recorded alongside the focused executable evidence.
