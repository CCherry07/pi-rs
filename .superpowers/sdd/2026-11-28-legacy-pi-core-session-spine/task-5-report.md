# Task 5 report

## Outcome

Managed resume now accepts Pi coding-agent v1, v2, and v3 JSONL through the existing staged import transaction. The active session uses a generated v4 journal while the selected Legacy source remains byte-identical. Startup open stages beside the selected source. Resume from an existing v4 journal continues to use that path directly.

Activation publishes one transient informational notice after `session_start` and before the manager publishes the replacement. Successful publication commits the staged destination. Preparation failure, switch cancellation, dropped transition work, and manager shutdown roll the stage back through ownership-based cleanup.

## Impact analysis

GitNexus exact method queries were unavailable before editing and returned `UNKNOWN`. Text searches confirmed the concrete callers. The indexed `PreparedAgentSession` structure reported critical upstream impact across 159 processes and 20 modules, so validation used workspace-level gates.

Final working-tree change analysis reported 5 indexed files, 12 symbols, 0 affected processes, and low risk. The comparison with `main` covered the broader feature branch and reported 56 files, 437 symbols, 609 affected processes, and critical risk. Neither result was partial or truncated.

## Desired red

The initial focused command was

```text
cargo test --locked -p pi-session legacy_resume -- --nocapture
```

The Legacy resume path failed before the implementation with `InvalidJson` and the message `is not a header`. Staging, migration notice, and cleanup expectations were absent.

## Implementation

- `SessionTarget::Open` retains the selected source and a generated destination.
- Legacy inspection occurs during target resolution after the switch hook has permitted the transition.
- v1 through v3 use `stage_session_import` and its prepared `SessionStore`.
- `PreparedAgentSession::with_activation_notice` emits a transient frontend and RPC notice after session activation.
- Replacement ordering remains validation, old-session shutdown, new `session_start`, migration notice, manager publication, and stage commit.
- v4 resume retains direct-path behavior and emits no migration notice.
- Architecture documentation records the resume transaction and destination rules.

## Verification

The following checks passed on the final inputs.

```text
cargo test --locked -p pi-session
cargo test --locked -p pi-rpc
cargo clippy --locked -p pi-session -p pi-rpc --all-targets -- -D warnings
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo fmt --all -- --check
git diff --check
cargo test --locked -p pi-session legacy_resume -- --nocapture
cargo test --locked -p pi-rpc --test commands legacy_resume -- --nocapture
node --test conformance/legacy-pi-core/test/C04-legacy-resume.test.mjs
```

The focused final results included six replacement lifecycle tests, two public Legacy resume tests, one RPC migration-notice test, and three Node C04 tests.

The unfiltered workspace test command reached the unchanged `pi-coding` integration case `codemode::depth_limit_store_values_survive_selected_branch_reload_and_disk_resume` and aborted with stack overflow and `SIGABRT`. The exact test reproduced in isolation. This repository already records the same baseline failure in `docs/mcp-post-auth-gap-matrix.md`. A workspace run filtering only that exact case completed successfully with 95 other `pi-coding` integration cases and every remaining workspace target.

## Conformance residual

The formal dual-product C04 receipt cannot run in this checkout because these runtime artifacts are absent.

```text
legacy/pi/packages/coding-agent/dist/bundle/cli.js
packages/pi/dist/cli.js
packages/pi/native/index.node
```

The Node test verifies the three versioned scenario definitions, byte-stable fixtures, RPC input, and result projector. Rust session and RPC tests execute the actual replacement, source preservation, migration notice, failure cleanup, cancellation cleanup, shutdown cleanup, and v4 direct-resume behavior.

## Review fix round

The replacement notice now belongs to `PreparedSessionCandidate` until publication. The final
ordering is old `session_shutdown`, new `session_start`, watch publication, migration notice, then
stage commit. `SessionSlot` records the exact revisioned notice for the published epoch under a
replacement-notice mutex. `SessionObservation` takes the same mutex while subscribing after a
replacement, returns the authoritative reset first, and then delivers the recorded notice once.
Observations created after publication begin at the current snapshot and do not replay it.

The focused regression was red before the change.

```text
cargo test --locked -p pi-session --test observation legacy_resume_notice_follows_replacement_reset_exactly_once -- --exact --nocapture
test legacy_resume_notice_follows_replacement_reset_exactly_once ... FAILED
Elapsed(())
```

The same command is green after the publication gate change. The complete `pi-session` package,
including all six observation integration tests, also passes.

Managed cancellation semantics retain the repository's `CompleteOnDrop` contract. A public
`PiSession::resume_session` request dropped after guarded preparation starts detaches its result and
finishes the Legacy replacement. A direct internal transition future remains cancellation-sensitive
and drops its staged candidate. Manager shutdown and explicit close use their cancellation signals
to roll back an unpublished candidate. The new public Legacy regression and the existing internal
transition and activated-unpublished close regressions cover these distinct boundaries. Activation
commit and watch publication are synchronous and infallible after validation. Plugin
`session_start` errors remain isolated by plugin dispatch.

C04 now executes the built `target/debug/pi` artifact through the verified Rust standalone driver,
private scenario sandboxes, and `ProcessRegistry`. The success cases feed `switch_session` and
`get_state` sequentially on one RPC connection because the product intentionally handles piped RPC
commands concurrently. v1, v2, and v3 assertions cover the migration notice, managed destination,
v4 header provenance, session identity, and byte-stable source. A migrated v4 file is resumed
directly without another notice. The malformed Legacy case runs through `runProductScenario` and
proves the current session and session directory remain stable. Internal pre-publication
cancellation has no product RPC injection seam and remains covered at the Rust transaction boundary.

The review-fix inputs passed the following gates.

```text
cargo build --locked -p pi-cli
cargo test --locked -p pi-session --test observation legacy_resume_notice_follows_replacement_reset_exactly_once -- --exact --nocapture
cargo test --locked -p pi-session --lib legacy_resume -- --nocapture
cargo test --locked -p pi-session --lib management::tests::close_cancels_activated_unpublished_replacement_without_publishing_candidate -- --exact --nocapture
cargo test --locked -p pi-rpc --test commands legacy_resume -- --nocapture
cargo test --locked -p pi-session
cargo test --locked -p pi-rpc
node --test conformance/legacy-pi-core/test/C04-legacy-resume.test.mjs
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace -- --skip codemode::depth_limit_store_values_survive_selected_branch_reload_and_disk_resume
cargo fmt --all -- --check
git diff --check
```

The unfiltered workspace run again reached the unchanged
`codemode::depth_limit_store_values_survive_selected_branch_reload_and_disk_resume` test and
aborted with stack overflow. The workspace rerun skipping only that exact recorded baseline passed
all remaining tests and documentation tests.

GitNexus `detect-changes --scope all` reported 12 files, 17 symbols, 609 affected processes, and
critical risk. The `main` comparison reported 64 files, 418 symbols, 609 affected processes, and
critical risk. Neither result reported partial or truncated analysis. The listed flows repeatedly
connect generic JavaScript identifiers such as `prepareLegacy` and `fail` to unrelated Rust and TUI
processes, so the risk signal was retained and checked against package tests, the filtered workspace
run, workspace Clippy, and the real CLI conformance test.

## Scoped review fix round 2

Legacy rollback now has direct deterministic barriers after preparation and activation. One test
cancels the internal transition while `session_start` is pending. A second closes the managed
session at the same boundary. Both prove that the staged destination is removed, the selected source
bytes remain identical, and the managed current session and path never publish the candidate. The
public `PiSession::resume_session` complete-on-drop contract remains covered separately.

`SessionObservation` now exposes a retained replacement notice at the authoritative observer cursor
revision. When the replacement snapshot advances after the notice is retained but before the
observer subscribes, the notice uses the greater snapshot/event revision. Reset, notice, and later
events therefore remain monotonic within the replacement epoch. The regression was red before the
implementation.

```text
cargo test --locked -p pi-session --test observation retained_legacy_notice_never_regresses_the_replacement_revision -- --exact --nocapture
assertion failed: notice_version.revision >= reset_version.revision
```

The notice delivery regression now uses a known subsequent event to prove that an existing observer
receives the migration notice once and a late observer does not replay it. It no longer uses a 20 ms
empty-window assertion.

The round 2 inputs passed these gates.

```text
cargo test --locked -p pi-session --lib legacy_resume_during_session_start -- --nocapture
cargo test --locked -p pi-session --test observation retained_legacy_notice_never_regresses_the_replacement_revision -- --exact --nocapture
cargo test --locked -p pi-session --test observation legacy_resume_notice_follows_replacement_reset_exactly_once -- --exact --nocapture
cargo test --locked -p pi-session
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo fmt --all -- --check
git diff --check
```

Round 2 did not change `pi-rpc` or C04 Node inputs, so those gates were not repeated. GitNexus
`detect-changes --scope all` reported 6 files, 1 symbol, 0 affected processes, and low risk. The
`main` comparison reported 64 files, 389 symbols, 9 affected execution flows, and high risk. Neither
result reported partial or truncated analysis. The pre-edit `ReplacementNotice` impact was critical
across 116 symbols, 159 processes, and 20 modules, while the exact `SessionObservation` and
`SessionSlot` impl targets remained unresolved. Text callers and the focused transaction tests
resolved those unknown method edges before editing.
