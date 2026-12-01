# Task 8 report

## Outcome

C11 now runs through the product driver with deterministic Task 7 lifecycle barriers. C11-01 covers failed preparation rollback and ordered concurrent reload, new, resume, and fork transitions. C11-02 covers manager close as dual-product evidence and binds the isolated close-tree variants to their owning Rust regressions. C11-03 observes provider and MCP mutation settlement together with complete generation cleanup.

The formal runner now admits manifest-declared product-divergence cells in formal mode. A `P` receipt requires a healthy bounded product result and either explicit `succeeded: true` semantic evidence or explicit `succeeded: false` evidence carrying the exact owning regression declared by the scenario. Dual comparison evidence remains isolated from product-divergence evidence, including provenance and receipt validation.

The correction is confined to the conformance harness. The initial Task 8 harness landed in commit `dc7205b218c252b205b332d06c9dcbf35114a28e`. The restart correction is recorded in the follow-up Task 8 commit.

## Lifecycle evidence

C11-01 configures the fixture model needed for materialized history, probes cleanup, prepared, activated, and before-publish states, and queues each Rust Node transition while the current candidate is held. The Legacy path follows its cleanup-before-prepare ordering and accounts for Legacy publishing session identity before its session-start hook returns. The projector requires ordered transition responses, continued session usability after failed preparation, and empty observed cleanup inventory.

C11-02 uses the product process and lifecycle extension for manager-close comparison. Slot, tree, in-flight, and activated-unpublished close behavior is represented by product-divergence cells backed by exact Rust regression references. Every cell requires a successful active-state probe and observed process, lock, and partial-file cleanup.

C11-03 submits a provider mutation before releasing the mutation barrier, then submits MCP registration and observes both through the current product APIs. Rust Node rebuilds held candidates across the provider and MCP mutations. The projector requires accepted mutation evidence, settled provider and MCP visibility, the declared publication sequence, and empty registered and closing inventories. The Rust standalone cell binds the same acceptance record to its owning Rust regression and still requires explicit cleanup evidence.

## C11-01 restart correction

C11-01 restart evidence now uses two verified product process executions. The first process records the active session and exits. The second process starts from the same session ID and session file before reload, new, resume, and fork transitions continue. Legacy and Rust Node success also require the restarted extension generation to cross its candidate-prepared barrier.

Failed candidate preparation proves reuse through the command registered by the startup extension generation. The command writes that generation ID to a marker, and the projector accepts reuse only when the marker matches the startup generation. Rust standalone reports its invalid-session rejection as `succeeded: false` and carries the exact `prepared_resume_validation_failure_aborts_before_publication` regression reference only when the process is healthy, the transition is rejected, the session remains unchanged, and lifecycle cleanup completes.

The product driver supports a bounded two-execution prepared sequence. It re-verifies and starts the same product artifact for each execution, short-circuits after the first unsuccessful execution, preserves each execution result, and publishes each execution's raw stdout and stderr alongside the aggregate process evidence. Aggregate text is decoded from the original captured bytes. A six-byte invalid UTF-8 sequence at the six-byte output limit remains complete and untruncated. A first-execution nonzero exit is classified as Failed. Timeout, cancellation, spawn failure, and truncation remain Blocked.

## Product evidence

The canonical clean-HEAD macOS formal runs produced these terminal receipts.

```text
/private/tmp/c11-02-formal-dc7205b
3 D, 8 P, 0 Blocked, 0 Failed
Rust source dc7205b218c252b205b332d06c9dcbf35114a28e, clean

/private/tmp/c11-03-formal-dc7205b
2 D, 1 P, 0 Blocked, 0 Failed
Rust source dc7205b218c252b205b332d06c9dcbf35114a28e, clean
```

C11-01 is declared for Linux in the canonical manifest. Its isolated macOS probe used a temporary probe-only manifest and clean temporary worktree.

```text
/private/tmp/c11-01-probe-final-26502
5 D, 1 P, 0 Blocked, 0 Failed
Rust probe source 83c810b6788286c45cc8a7441f5b276cf7596cc0, clean
```

The probe commit remains confined to the temporary worktree. The branch contains the canonical harness commit and no probe-only manifest change.

## Verification

The following checks passed on the final harness inputs.

```text
node --test conformance/legacy-pi-core/test/lifecycle-control.test.mjs
8 passed

node --test conformance/legacy-pi-core/test/C11-lifecycle.test.mjs
23 passed

node --test conformance/legacy-pi-core/test/manifest.test.mjs
19 passed

node --test conformance/legacy-pi-core/test/receipt.test.mjs
104 passed

node --test conformance/legacy-pi-core/test/product-driver.test.mjs
184 passed in 466236 ms

node --test conformance/legacy-pi-core/test/sandbox-process.test.mjs
22 passed

Node extension host focused suites
41 passed

Legacy extension focused suites
30 passed

TypeScript lifecycle fixture compilation
passed

cargo test -p pi-session --lib
241 passed

focused Rust MCP lifecycle regression
1 passed

focused dynamic MCP mutation regression
1 passed

cargo test --workspace -- --skip codemode::depth_limit_store_values_survive_selected_branch_reload_and_disk_resume
passed

cargo clippy --workspace --all-targets -- -D warnings
passed

cargo fmt --all -- --check
git diff --check
passed
```

The unfiltered workspace run reached the unchanged `codemode::depth_limit_store_values_survive_selected_branch_reload_and_disk_resume` stack overflow and exited with `SIGABRT`. The first workspace run with that case skipped encountered a timeout in `library::supervised::tests::multiple_direct_servers_share_one_startup_bound`. The exact test passed immediately afterward, and the complete skipped-workspace command passed on rerun.

## Graph analysis

GitNexus was refreshed after the scenario files were added. Final `detect-changes --scope all` completed without `partial` or `truncated` change-detection flags and reported 10 indexed files, 38 symbols, 598 affected processes, and critical risk.

The critical expansion connected test-local and harness-local names such as `notify`, `state`, `reason`, and `classifyProductDivergence` to unrelated Rust and TypeScript flows. Exact repository searches established the executable boundaries. `classifyProductDivergence` and `explicitScenarioSuccess` are called only by the formal runner and focused C11 tests. `projectRollback` and `projectMutation` are referenced only by their scenario declarations and owning C11 tests. The lifecycle `notify` callbacks are local to the lifecycle-control tests. The focused product-driver, receipt, manifest, lifecycle, workspace, and Clippy gates cover the changed runtime seams.

The restart-correction working tree used this change-detection command.

```text
node .gitnexus/run.cjs detect-changes --scope all --repo .
```

The command bound repository `pi-rs` at `/Users/bytedance/.t3/worktrees/pi-rs/feat-legacy-pi-core-con-4ae7b5c6a61e1514`. The worktree HEAD and index commit were both `53d761f91758a8c121105a7236bd8ad6bad98408`. The index was created at `2026-12-01T00:38:58.337Z`. Change detection completed without partial or truncated flags and reported 5 changed files, 43 changed symbols, 586 affected processes, and critical risk.

The changed-symbol expansion included ordinary JavaScript helpers together with TypeScript names parsed from extension source strings in `C11-01.mjs`. Those strings contain extension-local command handlers and lifecycle callbacks. Scenario preparation writes them to temporary `.ts` files that execute as generated extension modules.

Exact production searches established these executable call boundaries.

- `runPreparedProductScenario` is called by `executeScenario` in `run.mjs` and by the public `runProductScenario` wrapper in `product.mjs`.
- `getProductResultEvidence` is called by `publishProcessEvidence` in `run.mjs`.
- `classifyProductDivergence` is called by `runFormal` in `run.mjs`.
- `projectConcurrentPublication` is called by `projectRollback` in `C11-01.mjs`.
- `prepareRollback` and `projectRollback` are selected dynamically through the `C11_01.createScenario` export names used by the verified scenario loader.
- `productExecutions` is produced by the C11-01 concurrent preparation path and consumed only by the product driver's prepared snapshot and execution path.

The reported hundreds of Rust and TypeScript processes arise from graph attachment through generic names inside the embedded extension text. Exact searches identify the production callers listed above. The critical result remains part of the review record.

Final change detection after the report and progress updates completed with the same command and repository identity. It reported 7 changed files, 27 changed symbols, 597 affected processes, and critical risk without partial or truncated flags. The changed-symbol list remained concentrated in `product.mjs` and the embedded extension text in `C11-01.mjs`.
