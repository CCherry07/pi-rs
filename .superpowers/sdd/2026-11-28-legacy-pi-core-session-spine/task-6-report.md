# Task 6 report

## Outcome

C04-05 now covers new, resume, fork-before, fork-at, tree navigation, labels, and session naming through the real RPC product surface. C04-06 covers manual and automatic compaction, stored branch summaries, queue ordering, abort retention, retry recovery, interrupted v4 reduction, context edits, usage, and unknown message extensions.

The scenarios declare response and event barriers instead of batching causally dependent RPC commands. Prepared fixture controls release held provider requests at named protocol boundaries. Projectors require the complete response set and terminal semantic evidence for each variant.

## Driver acceptance mismatch

The formal runner previously accepted RPC input only as one stdin buffer. Product commands in C04 are causally dependent, while the RPC implementation handles piped commands concurrently. Formal execution could therefore race session switches, compaction queries, queue submissions, and abort settlement even though the focused test sent those actions sequentially.

The product driver now accepts declarative `{ send, waitFor }` RPC steps. Prepared scenarios may add `{ control }` steps for fixture-only barriers. `runBounded` supports one interactive input driver and preserves bounded output, timeout, cancellation, process-tree cleanup, and typed failure evidence when that driver fails. `run.mjs` validates and transports the same field into formal execution.

The focused red cases were

```text
RPC step sequences wait for declared product records before sending the next command
prepared RPC step sequences can release a deterministic fixture barrier
```

The first fixture reports the second command as unsuccessful when it arrives before the delayed first response. The previous batch-stdin path exposed that failure. The second case was rejected by the previous product input schema and had no mid-sequence control seam.

## Queue recovery ruling

Abort-retained live steering and follow-up messages reopen as durable `NextRun` input. The product regression reads the v4 journal and proves two nonempty distinct target IDs in steering-then-follow-up order. A second Rust CLI process reports two pending messages, projects `steer second` and `follow third` exactly once through RPC `clear_queue`, and reports an empty queue afterward.

Ordinary prompts continue to preserve reopened `NextRun` input behind the explicit recovery boundary recorded in `docs/architecture.md`. If C04 acceptance requires automatic execution of those recovered items, the product needs a separately specified RPC or TUI surface for native `run_next_queued` admission.

## Impact analysis

GitNexus could not resolve the new uncommitted scenario and projector symbols. Exact text searches confirmed their local callers. A query for the generic helper name `runInteractiveScenario` reported critical impact across unrelated Rust, TypeScript, Markdown, and MCP symbols. The helper implementation was left unchanged, and the new queue regression was added as an independent test.

The final pre-commit working-tree analysis reported 9 files, 1 indexed symbol, 0 affected processes, and low risk. It did not report partial or truncated analysis. New scenario and test files remain outside the indexed HEAD, so their concrete coverage comes from the C04 and product-driver suites.

## Verification

The following checks passed on the current inputs.

```text
node --test conformance/legacy-pi-core/test/C04-navigation-recovery.test.mjs
node --test conformance/legacy-pi-core/test/product-driver.test.mjs
node --test conformance/legacy-pi-core/test/manifest.test.mjs
cargo test --locked -p pi-session
npm run check
cargo fmt --all -- --check
git diff --check
```

The Node results were 9 C04 tests, 157 product-driver tests, and 19 manifest tests. The product-driver suite included formal execution, provenance binding, publication atomicity, and fault-injection paths.

## Product artifacts

The available formal artifacts are

```text
target/debug/pi
packages/pi/dist/bin/pi.js
packages/pi/pi-napi.darwin-arm64.node
legacy/pi/packages/coding-agent/dist/bundle/cli.js
```

Legacy model-data hydration from the checkout stalled. The matching published `@earendil-works/pi-ai@1.7.0` package supplied the generated model data. The Legacy checkout accepted it with `check:model-data`, and `npm run build:offline` produced the bundle.

## Formal execution

Formal C04-05 and C04-06 were attempted from commit `0e17f9f` through `conformance/legacy-pi-core/drivers/run.mjs` with absolute artifact paths. Both commands exited with status 2 before product launch and published no receipt.

The fail-closed cause is the manifest-declared provenance input below, which is absent from the current worktree and commit history.

```text
conformance/legacy-pi-core/fixtures/session-history.mjs
```

A read-only diagnostic invocation exposed the wrapped `ENOENT` from `hashOpenFile` while `cliMain` constructed fixture hashes. `resolveArtifacts({ formal: true })` separately verified all four product artifacts, Rust commit `0e17f9f`, Legacy oracle commit `2126569de40d5595dd3f41f7af126001f04c1de0`, and clean source identities. Formal receipts require the declared session-history fixture to be supplied by its owning conformance task.
