# Task 7 report

## Outcome

The conformance harness now provides deterministic, one-shot lifecycle barriers for
`candidatePrepared`, `candidateActivated`, `beforePublish`, `descendantAcquiring`, and
`mutationSubmitted`. A controller waits for explicit protocol arrivals and `release(name)` sends the
only corresponding release. Unknown barriers, early releases, repeated arrivals, repeated releases,
and invalid resource transitions return typed lifecycle-control errors.

The control plane uses an authenticated loopback socket carried through
`PI_CONFORMANCE_LIFECYCLE_CONTROL`. Product stdout and stderr remain dedicated to product protocol
and presentation evidence. The controller listener is registered through the existing
`ProcessRegistry` closeable surface, and tracked product processes cancel unresolved barrier waiters
when they close.

Resource snapshots expose `registered`, `closing`, and `closed` inventories for child PIDs,
listeners, lock files, session registrations, callback IDs, and partial files. Process and listener
state follows close events. Lock and partial-file state follows recursive snapshots of declared
sandbox roots. Session and callback state arrives through the same authenticated control protocol.

The TypeScript extension maps the current extension contract onto the lifecycle barriers. Extension
factory preparation reaches `candidatePrepared`. `session_start` reaches `candidateActivated` and
`beforePublish`. `session_before_fork` reaches `descendantAcquiring`. The
`lifecycle-mutation` command reaches `mutationSubmitted`. `session_shutdown` moves its session and
callback inventory through closing to closed before releasing the control client.

## TDD record

The initial focused run contained only the contract test and failed because the controller fixture
was absent.

```text
node --test conformance/legacy-pi-core/test/lifecycle-control.test.mjs
ERR_MODULE_NOT_FOUND
Cannot find module 'conformance/legacy-pi-core/fixtures/lifecycle-control.mjs'
1 failed
```

The implemented fixture then passed all five focused cases.

```text
node --test conformance/legacy-pi-core/test/lifecycle-control.test.mjs
5 passed
```

The focused cases prove explicit arrival and release, one release per barrier, unknown and duplicate
transition rejection, process-exit cancellation, complete resource-state inventories, filesystem
cleanup observation, and extension lifecycle integration over the control socket.

## Runtime compatibility

The lifecycle extension prepared successfully through both current JavaScript extension loaders.

```text
Legacy Pi loadExtensions
1 extension, 0 loader errors

packages/pi ExtensionHost prepareGeneration
1 agent plugin, 1 session plugin
```

Both checks held `candidatePrepared` inside the real async extension factory until the controller
released it.

## ProcessRegistry and GitNexus

GitNexus was refreshed from the Task 6 HEAD before implementation. The upstream impact query for
`ProcessRegistry` reported critical risk with 201 impacted symbols and 159 affected processes. The
implementation therefore consumes its existing `spawn`, `registerCloseable`, and `snapshot`
contracts through the new fixture boundary.

The new lifecycle symbols were absent from the indexed HEAD and returned `risk: UNKNOWN`. Exact
searches confirmed their definitions and local focused-test callers while the files were
uncommitted. Final task-level change detection is recorded below after the completed working-tree
analysis.

## Verification

Fresh checks on the final source inputs passed.

```text
node --test conformance/legacy-pi-core/test/lifecycle-control.test.mjs
5 passed

node --test conformance/legacy-pi-core/test/sandbox-process.test.mjs
22 passed

packages/pi/node_modules/.bin/tsc --noEmit \
  --target ES2022 --module NodeNext --moduleResolution NodeNext \
  --skipLibCheck --types node \
  conformance/legacy-pi-core/fixtures/lifecycle-extension.ts
passed

Legacy Pi loadExtensions lifecycle preparation check
passed

packages/pi ExtensionHost lifecycle preparation check
passed

node --check conformance/legacy-pi-core/fixtures/lifecycle-control.mjs
node --check conformance/legacy-pi-core/test/lifecycle-control.test.mjs
git diff --check
passed
```

Validation used the harness-focused tier. Cargo workspace tests and Clippy were omitted because the
change adds conformance JavaScript/TypeScript fixtures and tests without Rust executable changes.

## Design decisions

The brief allowed an inherited pipe or loopback control socket. The implementation uses a loopback
socket so Legacy Pi and the Node-hosted Rust extension runtime consume the same fixture without a
shared product-driver change. A random per-controller token authenticates every client before any
barrier or resource transition.

Each controller instance owns one arrival and one release for every named barrier. Scenarios that
need repeated lifecycle generations create a controller for each observed candidate. Resource
history remains available after cleanup so Task 8 can distinguish activated resources that entered
closing and closed states before publication.

Filesystem inventory classifies names ending in `.lock` as lock files. It classifies `.partial`,
`.partial.*`, and `.partial-*` names as partial files. Task 8 can also use explicit resource
transitions when a product uses a different temporary-file convention.

## GitNexus final analysis

The final working-tree analysis completed without `partial` or `truncated` change-detection flags.

```text
Changes: 4 files, 1 symbol
Affected processes: 587
Risk level: critical
Changed symbol: setImmediatePromise
```

GitNexus name-fallback expansion associated the test-local pending-promise helper with 587 unrelated
workspace flows. Exact repository search found its definition and only caller in
`lifecycle-control.test.mjs`. Earlier iterations produced the same expansion for other test-local
constants until those constants moved inside their owning tests. The critical graph warning remains
recorded here. The focused lifecycle suite, the ProcessRegistry/sandbox suite, and both current
extension-loader checks cover the executable boundaries introduced by this task.

## Review fix round 1

The lifecycle mutation command now waits at `mutationSubmitted` and then calls the current
`pi.registerMcpServer()` API with a disabled fixture server. The authenticated control protocol
publishes one immutable mutation result with an `accepted` or `rejected` outcome. Rejections retain
the owner error message and still fail the command invocation. The Node host regression asserts the
exact runtime notification for acceptance and the thrown owner decision for rejection.

Session-registration and callback inventory comes from the current `ExtensionHost` generation
manifest. The regression registers those observed IDs with the controller, invokes the real session
hooks, and moves the IDs to `closing` only after the extension reaches `cleanupStarted`. Shutdown
remains blocked while the closing snapshot is inspected. The IDs enter `closed` only after
`retireGeneration` completes and a subsequent invocation confirms that the generation is retired.

Filesystem inventory now classifies names ending in `.tmp` as partial session files. The focused
regression observes a created `session.json.tmp` in `registered`, removes it, and then observes the
same path in `closed`.

### Fix-round TDD record

The first fix-round run had four passing baseline cases and three expected failures.

```text
packages/pi/node_modules/.bin/tsx --test \
  conformance/legacy-pi-core/test/lifecycle-control.test.mjs

4 passed
3 failed

session .tmp files remain partial resources through removal
expected session.json.tmp, received []

the current extension host exposes accepted mutation and retirement evidence
expected { outcome: "accepted" }, received undefined

the current extension host exposes rejected mutation evidence
expected { outcome: "rejected", ... }, received undefined
```

A cleanup-barrier mutation check changed the awaited barrier to a non-blocking request for one run.
The owner closed the control socket before release and the regression failed with `EPIPE`. Restoring
the awaited barrier returned the focused suite to green.

### Fix-round verification

Fresh checks on the final executable inputs passed.

```text
node --test conformance/legacy-pi-core/test/lifecycle-control.test.mjs
7 passed

node --test conformance/legacy-pi-core/test/sandbox-process.test.mjs
22 passed

packages/pi/node_modules/.bin/tsx --test \
  packages/pi/test/extension-mcp.test.ts \
  packages/pi/test/extension-host.test.ts
41 passed

legacy/pi/node_modules/.bin/vitest run \
  packages/coding-agent/test/mcp-extension.test.ts \
  packages/coding-agent/test/suite/regressions/9540-extension-loader-lazy.test.ts
2 files passed, 30 tests passed

packages/pi/node_modules/.bin/tsc --noEmit \
  --target ES2022 --module NodeNext --moduleResolution NodeNext \
  --skipLibCheck --types node \
  ../../conformance/legacy-pi-core/fixtures/lifecycle-extension.ts
passed

Legacy Pi loadExtensions lifecycle mutation and cleanup check
passed

node --check conformance/legacy-pi-core/fixtures/lifecycle-control.mjs
node --check conformance/legacy-pi-core/test/lifecycle-control.test.mjs
passed
```

Validation used the harness-focused tier. The change affects JavaScript and TypeScript conformance
fixtures and tests, so Rust workspace compilation, tests, and Clippy were not run.

### Fix-round GitNexus analysis

GitNexus was refreshed to `707dde9b` before editing. Fixture symbols returned `risk: UNKNOWN` because
the graph did not index their definitions. Exact repository searches confirmed their definitions and
focused callers. `ExtensionHost` context resolved its source, test importers, preparation, callback,
MCP mutation, and retirement methods without an associated execution-flow record.

Final code-level change detection completed without `partial` or `truncated` flags.

```text
Changes: 3 files, 1 symbol
Affected processes: 601
Risk level: critical
Changed symbol: setImmediatePromise
```

The critical expansion is the same name-fallback collision recorded for the initial Task 7 change.
Exact search finds `setImmediatePromise` only at its test-local definition and its single
`assertPending` call. The focused lifecycle suite, both host implementations' MCP and loader tests,
and the ProcessRegistry suite cover the executable boundaries changed in this round.

## Review fix round 2

The lifecycle controller now wraps the real `ExtensionHost.dispatch` boundary through
`trackExtensionHost()`. A successful `prepareGeneration` response supplies the generation manifest,
session-plugin registrations, and callback IDs. The controller records those owner-observed
resources as `registered` without test-authored resource transitions.

Arrival at the real `cleanupStarted` barrier advances the observed generation inventory to
`closing`. A successful `retireGeneration` dispatch advances the same inventory to `closed`. The
regression also invokes a retired callback and confirms that the owner no longer exposes the
generation before inspecting the closed snapshot.

Direct resource transitions cannot close an observed resource while its generation remains active.
The controller returns `ERR_LIFECYCLE_OWNER_ACTIVE`, and a follow-up snapshot retains the callback in
`registered`.

### Round 2 TDD record

The desired owner-observation API first failed at its entry point.

```text
node --test --test-name-pattern='accepted mutation and retirement evidence' \
  conformance/legacy-pi-core/test/lifecycle-control.test.mjs

control.trackExtensionHost is not a function
1 failed
```

After the dispatch wrapper began ingesting manifests, the negative regression still failed because
the recorded callbacks did not yet retain owner identity.

```text
Missing expected rejection.
1 failed
```

Attaching the observed generation ID to each owner resource made manual closure reject and preserved
the owner-derived state sequence.

### Round 2 verification

Fresh checks on the final executable inputs passed.

```text
node --test conformance/legacy-pi-core/test/lifecycle-control.test.mjs
7 passed

node --test conformance/legacy-pi-core/test/sandbox-process.test.mjs
22 passed

packages/pi/node_modules/.bin/tsx --test \
  packages/pi/test/extension-mcp.test.ts \
  packages/pi/test/extension-host.test.ts
41 passed

legacy/pi/node_modules/.bin/vitest run \
  packages/coding-agent/test/mcp-extension.test.ts \
  packages/coding-agent/test/suite/regressions/9540-extension-loader-lazy.test.ts
2 files passed, 30 tests passed

Legacy Pi loadExtensions lifecycle mutation and cleanup check
passed

node --check conformance/legacy-pi-core/fixtures/lifecycle-control.mjs
node --check conformance/legacy-pi-core/test/lifecycle-control.test.mjs
git diff --check
passed
```

Validation used the harness-focused tier. The executable changes remain within JavaScript
conformance fixtures and tests, so Rust workspace compilation, tests, and Clippy were not run.

### Round 2 GitNexus analysis

GitNexus was refreshed to `5041fd00` before editing. Impact queries for
`createLifecycleControl`, `freezeSnapshot`, and its local `transitionResource` helper returned
`risk: UNKNOWN` because the fixture definitions are outside the indexed symbol set. Exact repository
searches found their definitions and focused callers in the lifecycle fixture and test.

Code-level change detection completed without `partial` or `truncated` flags. It saw both changed
files and reported that neither hunk overlapped an indexed symbol. The focused lifecycle regression,
the host MCP and retirement suites, the Legacy loader and MCP suites, and the ProcessRegistry suite
provide the executable evidence for this unindexed fixture boundary.

## Review fix round 3

The lifecycle controller now owns independent barriers, mutation results, inventories, cleanup
signals, and filesystem roots for each fixture generation. The generation ID crosses the extension
environment and every authenticated client record. Snapshots, process and listener probes, host
observations, and resource assertions all require the same explicit fixture generation ID.

Resource state now comes from controller observations. Process and listener close events record
closure, filesystem scans record file appearance and removal, a generation's `cleanupStarted`
arrival advances only that generation's live inventory to `closing`, and successful host retirement
closes only the manifest resources bound to that fixture generation. The controller and client no
longer expose the manual `resource()` transition API. `assertResourceState()` reads the observed
inventory and returns `ERR_LIFECYCLE_RESOURCE_STATE` when a live resource is claimed as closed.

The host regression prepares two live extension generations through one `ExtensionHost`. Cleanup
and retirement of the active fixture generation leave the candidate generation's callback inventory
registered until its own cleanup and retirement sequence runs.

### Round 3 TDD record

The generation-scoped test API first failed against the prior root contract.

```text
node --test conformance/legacy-pi-core/test/lifecycle-control.test.mjs

8 failed
Lifecycle inventory roots must be non-empty paths
```

After the controller, protocol, and extension environment adopted fixture generation IDs, the same
focused suite passed all eight cases.

### Round 3 verification

Fresh checks on the final executable inputs passed.

```text
node --test conformance/legacy-pi-core/test/lifecycle-control.test.mjs
8 passed

node --test conformance/legacy-pi-core/test/sandbox-process.test.mjs
22 passed

packages/pi/node_modules/.bin/tsx --test \
  packages/pi/test/extension-mcp.test.ts \
  packages/pi/test/extension-host.test.ts
41 passed

legacy/pi/node_modules/.bin/vitest run \
  packages/coding-agent/test/mcp-extension.test.ts \
  packages/coding-agent/test/suite/regressions/9540-extension-loader-lazy.test.ts
2 files passed, 30 tests passed

packages/pi/node_modules/.bin/tsc --noEmit \
  --target ES2022 --module NodeNext --moduleResolution NodeNext \
  --skipLibCheck --types node \
  ../../conformance/legacy-pi-core/fixtures/lifecycle-extension.ts
passed

node --check conformance/legacy-pi-core/fixtures/lifecycle-control.mjs
node --check conformance/legacy-pi-core/test/lifecycle-control.test.mjs
git diff --check
passed
```

Validation used the harness-focused tier. The executable changes remain within JavaScript and
TypeScript conformance fixtures and tests, so Rust workspace compilation, tests, and Clippy were not
run.

### Round 3 GitNexus analysis

GitNexus was refreshed to `ad795e9f` before editing. Impact queries for
`createLifecycleControl`, `freezeSnapshot`, `transitionResource`, `lifecycleExtension`,
`connectLifecycleControl`, and `LIFECYCLE_BARRIER_NAMES` returned `risk: UNKNOWN` because these
fixture symbols were outside the resolvable indexed caller graph. Exact repository searches
confirmed their definitions and callers within the lifecycle fixture, extension, and focused test.

Final working-tree change detection completed without `partial` or `truncated` flags.

```text
Changes: 3 files, 1 symbol
Affected processes: 587
Risk level: critical
Changed symbol: withControl
```

GitNexus expanded the test-local `withControl` helper by name into 587 unrelated workspace flows.
Exact repository search found the helper definition and its eight calls only in
`lifecycle-control.test.mjs`. The critical graph warning remains recorded with focused coverage of
the lifecycle controller, process registry, Node extension host, and Legacy extension loader.
