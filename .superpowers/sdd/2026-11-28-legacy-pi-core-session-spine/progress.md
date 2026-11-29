# SDD ledger — plan: /Users/bytedance/.t3/worktrees/pi-rs/feat-legacy-pi-core-con-4ae7b5c6a61e1514/docs/superpowers/plans/2026-11-28-legacy-pi-core-session-spine.md

## Recovery state

- Branch: `feat/legacy-pi-core-conformance`
- Entry HEAD for Task 5: `3e06c37f515ceee6c041ac9dc5cf7683134d4adf`
- Task 4: complete (commit `3e06c37`, independent review clean).
- Ruling: Tasks 1–3 remain deferred while the session interoperability spine proceeds through Tasks 4–5, following the priority recorded in the earlier foundation ledger. Cost if wrong: product conformance scenarios arrive after their owning session capability instead of exposing differences first.

## Shared-file and interface scan

| Tasks | Shared seam | Finding |
| --- | --- | --- |
| 1 → 3/6 | Scripted provider requests, tool pairing, raw evidence | Consistent. Later persistence and recovery scenarios consume the same provider evidence without changing it. |
| 2 → 9 | Platform tool behavior and CI shards | Consistent. Platform-specific C03 evidence remains separate from session storage. |
| 3 → 4/5/6 | Pi v4 persistence, replay and resume | Consistent. Task 4 owns the compatibility codec and Task 5 reuses it without changing v4 storage. |
| 4 → 5 | `stage_session_import`, exact prepared `SessionStore`, RAII rollback | Task 4 completed this seam in `3e06c37`; Task 5 must consume it rather than add another converter. |
| 5 → 6 | Transparent resume path, notice and selected v4 destination | Consistent. Navigation/recovery scenarios observe the published path and history produced by Task 5. |
| 7 → 8 | Lifecycle barriers and resource inventories | Consistent. Task 8 consumes named barriers without embedding timing sleeps. |
| 8 → 9 | C11 evidence and CI gate | Consistent. CI shards consume terminal receipts and platform applicability from the manifest. |

## Per-task consistency scan

| Task | Finding |
| --- | --- |
| 1 | Scenario tests, fixture controls and formal comparison describe the same C02 behavior. |
| 2 | Side-effect/process records cover the named C03 tools and platform variants. |
| 3 | Tests and projectors preserve raw v4 bytes and interrupted call/result invariants. |
| 4 | Completed implementation moved codec ownership into Session History and preserved the plugin adapter. |
| 5 | Tests require staged legacy resume, failure cleanup, unchanged v4 resume and product/RPC notice. The existing Task 4 prepared-store transaction is the binding implementation seam. |
| 6 | Scenarios use product/RPC surfaces and keep Rust-native recovery evidence separate from Legacy comparison. |
| 7 | Control protocol and barrier tests match the named inventory interface. |
| 8 | C11 cases consume Task 7 barriers and route product defects to owning Rust modules. |
| 9 | Tranche commands cover every scenario/test created by Tasks 1–8 and require workspace gates. |

## Task 5 review loop

- Task 5 implementer: commit `4d3020ba` (`feat(session): resume legacy history through staged copy`). Rust staged resume, RPC notice assertions and C04 scenario definitions were added; focused/package/static gates passed. Unfiltered workspace tests retained only the protected depth-512 stack overflow. Formal dual-product execution lacked built Legacy/Rust/Node artifacts.
- Task 5 review round 1: NEEDS FIXES. Accepted findings: migration notice is emitted before replacement observation can subscribe, C04 Node coverage does not execute a product endpoint, and activation/publication failure behavior needs direct proof. Review also reported public caller cancellation as a Critical conflict.
- Task 5 Ruling: preserve the existing managed complete-on-drop contract. Cancellation before the lifecycle gate performs no preparation. Once guarded replacement work has started, dropping the public `resume_session` caller detaches the result and the manager completes the replacement; the publication guard remains transaction-owned and commits on success or rolls back on internal cancellation/failure. Task 5's “dropped future removes destination” applies to dropped candidate/transition work before publication, not the public result future after managed work detaches. Cost if wrong: a caller treating future drop as an abort may observe the already-authorized replacement publish later, which is the repository's existing replacement behavior.
- Task 5 review fix round: the migration notice moved behind watch publication and is retained as a revisioned, epoch-scoped transient for crossing `SessionObservation` subscribers. A public Legacy `resume_session` CompleteOnDrop regression now complements the internal transition-drop and close/shutdown rollback coverage. C04 executes the verified Rust standalone CLI for v1-v3 migration, v4 direct resume, source preservation, managed destination provenance, notice delivery, and malformed-input cleanup. Focused tests, complete `pi-session` and `pi-rpc` packages, the real C04 Node test, and workspace Clippy passed before the fix-wave commit.
- Task 5 review fix gates: the unfiltered workspace run reproduced only the recorded depth-512 `pi-coding` stack overflow. Skipping that exact case passed the rest of the workspace. GitNexus working-tree and `main` comparison analyses both reported critical risk and 609 processes without partial or truncated output; their sampled flows contain cross-language generic-name false associations, so the full Rust and product gates remain the concrete regression evidence.
- Task 5 scoped review fix round 2: deterministic `session_start` barriers now prove direct transition cancellation and manager close remove a prepared Legacy destination without publishing it or changing the source. Retained migration notices use the post-reset observer cursor revision, including when the replacement snapshot advances before subscription. The notice once/late-observer assertions use a known subsequent event instead of a timing window. The focused regressions, complete `pi-session`, and workspace Clippy passed; `pi-rpc` and C04 Node inputs were unchanged. GitNexus reported 6 files, 1 symbol, 0 affected processes, and low working-tree risk; the `main` comparison reported 64 files, 389 symbols, 9 flows, and high risk without partial or truncated output.
- Task 5: complete (commits `3e06c37..7984465`, review clean).

## Task 6 review loop

- Task 6 implements C04-05 navigation and C04-06 compaction, queue, abort, retry, and interrupted recovery through the real Rust RPC product surface. Scenario projectors require exact response sets and terminal semantic evidence.
- Task 6 driver ruling preserves formal acceptance ordering with declarative `{ send, waitFor }` steps and prepared fixture controls. This is required because the RPC product handles piped commands concurrently. `product.mjs`, `process-registry.mjs`, and `run.mjs` carry only the generic interactive input contract needed by formal scenarios.
- Task 6 queue recovery ruling preserves the existing explicit recovery boundary. Reopened abort-retained input remains `NextRun`. The real RPC `clear_queue` surface proves durable distinct IDs, steering-then-follow-up order, exactly-once projection, and empty post-clear state. Ordinary prompts do not consume reopened `NextRun` input. If C04 acceptance requires automatic execution, a later product task must specify and expose native queued admission through RPC or TUI.
- Task 6 artifact provenance uses generated model data from the matching published `@earendil-works/pi-ai@1.7.0` package after checkout hydration stalled. The Legacy checkout accepted those bytes with `check:model-data`, and its offline build produced the formal bundle.
- Task 6 fresh gates passed before formal execution. C04 passed 9 tests, the product driver passed 157 tests, the manifest passed 19 tests, `pi-session` passed its complete package suite, `packages/pi` type checking passed, and formatting plus `git diff --check` passed.
- Task 6 final pre-commit GitNexus analysis reported 9 files, 1 indexed symbol, 0 affected processes, and low risk without partial or truncated output. New scenario and test files are outside the indexed HEAD and are covered by the real product suites.
- Task 6 formal C04-05 and C04-06 attempts from commit `0e17f9f` exited before product launch and published no receipts. The runner failed while hashing the manifest-declared but absent `conformance/legacy-pi-core/fixtures/session-history.mjs`. A separate formal artifact resolution verified the Rust and Legacy worktrees were clean, the Legacy oracle commit matched, and all four product artifacts were available. The owning conformance fixture task must supply that provenance input before formal receipts can run.
