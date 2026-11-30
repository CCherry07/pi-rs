# Task 8 report

## Outcome

C11 now runs through the product driver with deterministic Task 7 lifecycle barriers. C11-01 covers failed preparation rollback and ordered concurrent reload, new, resume, and fork transitions. C11-02 covers manager close as dual-product evidence and binds the isolated close-tree variants to their owning Rust regressions. C11-03 observes provider and MCP mutation settlement together with complete generation cleanup.

The formal runner now admits manifest-declared product-divergence cells in formal mode. A `P` receipt requires a healthy bounded product result and a projector result with explicit `succeeded: true`. Dual comparison evidence remains isolated from product-divergence evidence, including provenance and receipt validation.

No Rust product change was required. The completed harness is commit `dc7205b218c252b205b332d06c9dcbf35114a28e`.

## Lifecycle evidence

C11-01 configures the fixture model needed for materialized history, probes cleanup, prepared, activated, and before-publish states, and queues each Rust Node transition while the current candidate is held. The Legacy path follows its cleanup-before-prepare ordering and accounts for Legacy publishing session identity before its session-start hook returns. The projector requires ordered transition responses, continued session usability after failed preparation, and empty observed cleanup inventory.

C11-02 uses the product process and lifecycle extension for manager-close comparison. Slot, tree, in-flight, and activated-unpublished close behavior is represented by product-divergence cells backed by exact Rust regression references. Every cell requires a successful active-state probe and observed process, lock, and partial-file cleanup.

C11-03 submits a provider mutation before releasing the mutation barrier, then submits MCP registration and observes both through the current product APIs. Rust Node rebuilds held candidates across the provider and MCP mutations. The projector requires accepted mutation evidence, settled provider and MCP visibility, the declared publication sequence, and empty registered and closing inventories. The Rust standalone cell binds the same acceptance record to its owning Rust regression and still requires explicit cleanup evidence.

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
7 passed

node --test conformance/legacy-pi-core/test/manifest.test.mjs
19 passed

node --test conformance/legacy-pi-core/test/receipt.test.mjs
104 passed

node --test conformance/legacy-pi-core/test/product-driver.test.mjs
167 passed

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
