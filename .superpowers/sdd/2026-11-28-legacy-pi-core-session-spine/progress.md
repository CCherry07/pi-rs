# SDD ledger — plan: /Users/bytedance/.t3/worktrees/pi-rs/feat-legacy-pi-core-con-4ae7b5c6a61e1514/docs/superpowers/plans/2026-11-28-legacy-pi-core-session-spine.md

## Recovery state

- Branch: `feat/legacy-pi-core-conformance`
- Task 9A entry HEAD: `5f001b888d8a5b6c313b904b08625b80a53d444e`
- Ruling: implement only each product's current format, protocol, and behavior. Legacy Pi remains the current behavior and capability oracle. Rust session import and resume accept native v4 only; Legacy formal cells use coding-agent's current v3 only for the Legacy endpoint. Cost if wrong: historical files require external conversion before use.
- Ruling: Tasks 1–3 remain deferred while the session spine proceeds through Tasks 4–9. Cost if wrong: their provider/tool acceptance arrives after the lifecycle tranche.
- Ruling: Task 9 proceeds in two stages. Stage 9A gates native v4 import and the implemented session-spine harness in routine CI. Product baseline shards follow the stable group CLI and reviewed hash-bound oracle captures. Cost if wrong: current session regressions gain routine coverage before the broader product matrix is available.

## Interface scan

| Tasks | Shared seam | Finding |
| --- | --- | --- |
| 3 → 4/5/6 | Native v4 persistence, replay, resume, import | Consistent. Current v4 staging and direct resume are the Rust boundary. |
| 5 → 6 | Current-format resume, navigation and recovery | Consistent. C04 uses endpoint-native current histories and compares semantics. |
| 7 → 8 | Lifecycle barriers and resource inventories | Consistent. Task 8 consumes named barriers without sleeps. |
| 8 → 9 | C11 evidence and CI gate | Consistent. CI consumes terminal receipts and platform applicability. |

## Current-format boundary correction

- Commits `e70f134d` and `eaf0cdb7` retain current-v4 staged import and prepared publication while removing historical conversion, transparent historical resume, migration notices, and C04-04.
- Focused `pi-session`, session-transfer, RPC, manifest, workspace Clippy, formatting and diff gates passed. The unfiltered workspace run retained only the documented unchanged codemode depth-limit stack overflow.
- Review fix round 1/5 addressed synchronous `/import` validation by confirming first and running staging validation inside `spawn_blocking`.
- Current-format boundary: complete (commits `017f058..eaf0cdb`, review clean).
- Minor deferred to final branch review: add an owning-seam regression that v3 resume is rejected while the current session remains usable.
- Minor deferred to final branch review: remove any remaining transparent-migration wording in the session-spine plan.

## Task 6 review loop

- Commit `03138b24` adds endpoint-native session fixtures, causal and bounded RPC sequencing, native Rust RPC navigation/label commands, live tree/label/summary operations, exact queue semantics, and C04-05/C04-06 formal evidence.
- Formal C04-05 produced 21/21 terminal `D` receipts. Formal C04-06 produced 18/18 terminal `D` receipts. Both groups have zero Failed and zero Blocked cells.
- Fresh gates passed: C04 13/13 before review, sandbox 22/22, product-driver 161/161, manifest 19/19, complete `pi-session` and `pi-rpc`, workspace Clippy, formatting, diff check, and the workspace test gate with the single documented codemode case skipped.
- Review round 1 found fork projection did not require the exact message sequence and active leaf.
- Fix round 1/5 commit `3adecaf` requires exact fork-before and fork-at cuts, adds a negative regression, passes C04 14/14, and refreshes C04-05 to 21/21 terminal `D` receipts.
- Task 6: complete (commits `eaf0cdb..3adecaf`, review clean).

## Next task

## Task 7 review loop

- Commit `707dde9` added authenticated loopback lifecycle barriers, named releases, and resource inventories.
- Review round 1 found mutationSubmitted lacked a real mutation, cleanup evidence was fixture-authored, cleanup had no deterministic intermediate point, and `.tmp` files were absent.
- Fix round 1/5 commit `5041fd0` added real MCP mutation evidence, cleanupStarted, retirement confirmation, and `.tmp` discovery. Three findings were addressed; owner cleanup evidence remained test-authored.
- Fix round 2/5 commit `ad795e9` derived extension resources from host manifests and rejected manual closure while a generation remained active. Re-review found unowned process/listener/file states were still scriptable and cleanup was not generation-scoped.
- Fix round 3/5 commit `dd2bcab` removed public state mutation, derives process/listener/file/extension state from owners and probes, scopes barriers and cleanup to generation identity, and proves cleanup of one generation preserves a second active generation.
- Task 7 gates passed: lifecycle-control 8/8, sandbox 22/22, Node host 41/41, Legacy extension tests 30/30, TypeScript and syntax checks.
- Task 7: complete (commits `93ab396..dd2bcab`, review clean).
- Minor deferred to final branch review: confirm the final Task 8 integration exercises the Rust host lifecycle rather than relying only on direct Legacy handler calls.

## Next task

- Task 8 consumes Task 7 barriers for failed preparation, concurrent transitions, close trees, and provider/MCP mutation interleaving.

## Task 8 lifecycle conformance

- Commit `dc7205b` adds C11-01, C11-02, and C11-03 product scenarios, formal product-divergence receipts, lifecycle mutation evidence, manifest/schema coverage, and focused regressions.
- Clean-HEAD macOS formal C11-02 produced 3 `D` and 8 `P` receipts. C11-03 produced 2 `D` and 1 `P` receipt. Both runs had zero Failed and zero Blocked cells.
- C11-01 remains Linux-only in the canonical manifest. Its isolated clean macOS probe produced 5 `D` and 1 `P` receipt with zero Failed and zero Blocked cells.
- Final gates passed for lifecycle control, C11, manifest, receipt, product driver, sandbox process handling, both extension hosts, TypeScript compilation, pi-session, focused MCP regressions, workspace tests with the documented codemode stack-overflow case skipped, workspace Clippy, formatting, and diff checks.
- The first skipped-workspace run observed one MCP startup-bound timeout. Its exact rerun and the complete workspace command passed.
- GitNexus change detection completed without partial or truncated output and reported critical risk from generic harness symbol expansion into unrelated flows. Exact searches confirmed the changed named functions remain inside the conformance runner, scenarios, and focused tests.
- Task 8: complete. No Rust product change was required.

### C11-01 restart correction

- Concurrent restart evidence now runs two real verified product processes and requires the same session ID and session file across the process boundary. Legacy and Rust Node additionally require the restarted generation's candidate-prepared barrier.
- Failed preparation reuse is proven through the startup extension generation's own command marker. Rust standalone preflight evidence reports `succeeded: false` and qualifies for P only through an exact owning regression reference on complete evidence.
- Prepared product sequences preserve per-execution results and raw artifacts. Aggregate output is built from captured bytes, including invalid UTF-8 at the exact output limit.
- Formal sequence classification records a first nonzero exit as Failed and records timeout, cancellation, spawn failure, or truncation as Blocked.
- Fresh focused gates passed for invalid UTF-8 aggregation and formal sequence status classification. Fresh complete C11, manifest, receipt, and product-driver gates passed with 23, 19, 104, and 184 tests. The product-driver gate completed in 466236 ms.
- Working-tree change detection ran as `node .gitnexus/run.cjs detect-changes --scope all --repo .` against worktree and index commit `53d761f91758a8c121105a7236bd8ad6bad98408`. It completed without partial or truncated flags and reported 5 files, 43 symbols, 586 processes, and critical risk. Exact searches limit the production callers to the product driver, formal runner, and dynamically selected C11-01 scenario exports. TypeScript handlers parsed from extension source strings account for part of the unrelated flow expansion.
- Final change detection after the Task 8 report and progress updates reported 7 files, 27 symbols, 597 processes, and critical risk without partial or truncated flags. The same exact caller map and focused executable gates cover the changed production seams.

## Task 9 current session spine gate

- Stage 9A updates the platform import gate to `current_import` and adds an Ubuntu harness job for manifest, normalization, receipt, sandbox, lifecycle, C04 navigation/recovery, and C11 lifecycle coverage.
- `conformance/legacy-pi-core/README.md` records the current-format boundary, routine commands, artifact identity inputs, and the implemented C04/C11 product scenarios.
- Stage 9A gates passed with 309 Node harness tests, 8 focused history import tests, 11 `current_import` integration tests, and `git diff --check`.
- Product baseline shards remain the next Task 9 stage. They consume the stable group CLI and reviewed hash-bound captures for each declared platform cohort.

## Deferred Task 1 completion

- Commit `87df5e11` adds C02-02 through C02-04, the standalone scripted provider fixture, raw provider request and RPC event evidence, FIFO-barrier parallel tool ordering, retry classification, cancellation, and context-overflow coverage.
- Fresh gates passed with C02 11/11, including all eight variants through the real Rust RPC product, manifest 19/19, product-driver callback and barrier coverage 10/10, syntax checks, and diff checks.
- Baseline and formal C02 capture remain in Task 9B with the other reviewed hash-bound product shards.
- Task 1: complete.

## Deferred Task 2 completion

- C03-01 implements filesystem mutation plus relative, parent-relative, home-relative, and absolute path journeys. All five variants pass through the real Rust CLI and preserve exact bytes, SHA-256, mode, tool order, and result-before-continuation evidence.
- C03-02 implements `ls`, `find`, and `grep` ordering, context, and long-line truncation journeys. All three variants pass through the real Rust CLI with raw tool results and provider requests retained.
- C03-03 implements shell streaming, exit, timeout, cancellation, descendant cleanup, and the Windows PowerShell declaration. Observable ready files prevent empty startup updates from advancing cancellation, and cancelled output retains the final streamed text beside the abort result.
- C03-04 uses a deterministic 2400×4800 PNG to exercise startup `@image` processing and raw MCP tool-result normalization. Both paths retain the original SHA-256 and prove the normalized MIME, 1000×2000 dimensions, coordinate hint, content order, and provider handoff.
- Fresh gates passed with C03 16/16 through the real Rust product, manifest 19/19, syntax and diff checks, plus the complete planned tool and media package test set.
- Baseline and formal C03 capture remain in Task 9B with the other reviewed hash-bound product shards.
- Task 2: complete (commit `fc09596`).

## Deferred Task 3 completion

- C04-01 exercises lazy materialization across quit-before-response, shell-only (`bash`), and first assistant response, proving no JSONL is written before the first assistant `message_end` on Rust and v4 header/lane/sequence integrity after materialization.
- C04-02 exercises interrupted assistant omission (`interrupted-assistant-repair`) and dangling tool-call repair plus live tool-pair persistence before continuation (`interrupted-tool-pair-repair`). Executing C04-02 against the real Rust product exposed a real projection defect where `SessionContext::provider_messages()` and `runtime_message_converter()` replayed `StopReason::Aborted | StopReason::Error` assistant messages (and `repair_dangling_tool_calls` synthesized tool results for them).
- Owning Rust regressions were observed RED and fixed in `crates/pi-session/src/history/projection.rs` and `crates/pi-session/src/runtime/lifecycle.rs`, keeping interrupted assistant entries in history/runtime state while omitting them from provider projection.
- C04-03 exercises direct native v4 reopen via `switch_session`, proving retained path, restored model (`fixture-model-alt`) and thinking level (`high`), preserved unknown wire extensions and custom entries on disk and in `get_entries`, and strictly monotonic continuation from `nextSequence`.
- Fresh gates passed: `pi-session --lib` 243/243, `boundaries` 15/15, `compaction_recovery` 16/16, `system_history` 1/1, `C04-persistence.test.mjs` 5/5, `manifest.test.mjs` 19/19, `cargo clippy -p pi-session --all-targets -- -D warnings`, `cargo fmt --all -- --check`, and `git diff --check`.
- Task 3: complete (product fix commit `455f3f8`, conformance suite commit `a27fa60`).

## Task 9B session-spine tranche gate

- Updated `.github/workflows/ci.yml` (`conformance-harness`) to install the pinned Rust toolchain with `rust-cache` and run the complete session-spine conformance test suite serially (`--test-concurrency=1`, preventing concurrent `cargo build -p pi-cli` relink digest races across test files) covering `manifest`, `normalize`, `receipt`, `sandbox-process`, `lifecycle-control`, `C02-agent-turn`, `C03-tools`, `C04-persistence`, `C04-navigation-recovery`, and `C11-lifecycle`.
- Updated `conformance/legacy-pi-core/README.md` with the complete session-spine scenario list (`C02-02..04`, `C03-01..04`, `C04-01..03`, `C04-05..06`, `C11-01..03`) and routine CI command.
- Complete Node conformance harness gate passed: 341/341 tests (0 failures, 0 skipped).
- Tri-endpoint comparison (`legacy-node` at `2126569de40d5595dd3f41f7af126001f04c1de0`, rebuilt `rust-standalone`, rebuilt `rust-node` NAPI binding) on `C04-01..03`:
  - `C04-02` (`interrupted-assistant-repair`, `interrupted-tool-pair-repair`) and `C04-03` (`native-v4-reopen`): 100% identical semantic projection across all three endpoints.
  - `C04-01` (`lazy-materialization`): `rust-standalone` and `rust-node` match identically (`materializedBeforeAssistantEnd: false`, matching `AGENTS.md` and `docs/architecture.md` first-assistant materialization invariant), while pinned Legacy (`2126569d`, PR #10000) sets `materializedBeforeAssistantEnd: true` (materializing on first user message). Surfaced explicitly as a candidate product divergence rather than normalized away.
  - Note: untracked `codex-session-01a227ad-0f27-70c0-982d-bc5c64e1149c.md` in the worktree root causes strict clean-worktree `formal` runs to see `dirty: true`; preserved untouched as user-supplied session history.

## Post-merge alignment (2026-12-01)

- Commit `cb1d670d` merged `main` (`40934802`, including `Arc<RawValue>`, shared session journal records, `pi-owned` MCP transports/codec, and depth-safe codemode) and fixed `CustomMessageContent` streaming deserialization for `ContentBlock` raw blocks (`crates/pi-core/src/message/mod.rs`). Full `cargo test --workspace --exclude pi-napi`, `pi-napi` (4/4 with `dynamic_lookup`), `cargo clippy --workspace --all-targets -- -D warnings`, and `341/341` session-spine harness tests passed.
- Commit `2b42de1` aligned product version metadata to `2.0.0` across `.release-please-manifest.json`, `Cargo.toml`, `Cargo.lock`, `packages/pi/package.json`, and `packages/pi/package-lock.json` (`packages/pi` `npm test` 171/171, `release:check`, `release:matrix` green).
- Commit `a916701` aligned `C04-01` lazy materialization with Legacy Pi (`2126569d`, PR #10000): persistent sessions now materialize on the first `user` or `assistant` message while setup entries and shell-only `bash` runs stay unsaved. Updated `AGENTS.md`, `docs/architecture.md`, `pi-session`, and `C04-01.mjs`/`C04-persistence.test.mjs` (`pi-session` full suite + Clippy + `C04-persistence.test.mjs` 5/5 green).
- Updated master, session-spine, mcp, extensions, frontends, and release-gate plan docs to reflect completed status, `2.0.0` version alignment, and the greenfield/current-behavior-only rule (retiring historical MCP `servers`/URL-only migration tasks).
