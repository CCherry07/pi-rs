# Legacy Pi core conformance

This harness compares current Pi product behavior across the pinned Legacy Pi oracle, the Rust
standalone CLI, and the Rust Node host. Rust session scenarios use native Pi v4 history. Legacy
cells use the current history format exposed by the pinned oracle revision declared in
`manifest.json`.

## Continuous integration

The routine harness gate validates `manifest.json` and exercises all 47 scenario definitions —
session spine (`C02`, `C03`, `C04`, `C11`), composition (`C01`, `C05`, `C06`), extensions (`C07`),
MCP (`C08`), frontends (`C09`, `C10`, ACP), and packaging/release gate (`C12`) — alongside the
shared manifest, CLI, normalization, receipt, sandbox, lifecycle, extension-fixture, MCP-fixture,
divergence register, shard aggregation, baseline review, network sandbox, report renderer, and PTY
contracts.

```bash
node scripts/check-legacy-pi-core.mjs validate
env -u PI_RS_NATIVE_BINDING node --test --test-concurrency=1 conformance/legacy-pi-core/test/{manifest,cli,normalize,receipt,sandbox-process,lifecycle-control,extension-fixtures,mcp-fixtures,divergences,shards-baselines,network-sandbox,report,C01-launch-trust,C02-01,C02-agent-turn,C03-tools,C04-persistence,C04-navigation-recovery,C05-model-routing,C05-provider-auth,C05-provider-families,C06-prompts,C06-resources,C07-load-hooks,C07-patches-provider,C07-extension-ui,C07-reload-retirement,C07-exit-cleanup,C08-configured,C08-http-recovery,C08-oauth,C08-dynamic,C09-print-ndjson,C09-rpc,C09-acp,C11-lifecycle,C12-host-selection,C12-release}.test.mjs
env -u PI_RS_NATIVE_BINDING python3 -m unittest -v conformance/legacy-pi-core/test/pty_driver_test.py conformance/legacy-pi-core/test/C10_tui_test.py
```

The platform matrix also verifies native v4 import behavior through the owning `pi-session` tests.

```bash
cargo test --locked -p pi-session --lib history::import::tests::
cargo test --locked -p pi-session --test current_import
```

## Product evidence

Capture and formal runs use a clean checkout of the pinned Legacy Pi oracle and the exact product
artifacts under test. Supply these four artifact arguments.

- `--legacy-dir` points to the clean pinned oracle checkout.
- `--rust-cli` points to the standalone `pi` executable.
- `--node-cli` points to the built Node host entry point.
- `--native-binding` points to the native binding loaded by the Node host.

Run one declared scenario at a time. The receipt directory must be outside the checked-in baseline
tree.

```bash
node conformance/legacy-pi-core/drivers/run.mjs formal \
  --manifest conformance/legacy-pi-core/manifest.json \
  --scenario C11-02 \
  --legacy-dir "$LEGACY_PI_DIR" \
  --rust-cli "$RUST_PI" \
  --node-cli "$NODE_PI" \
  --native-binding "$PI_RS_NATIVE_BINDING_UNDER_TEST" \
  --receipt-dir "$CORE_RECEIPTS/c11-02-formal"
```

Use `capture` in place of `formal` to produce a review candidate from the pinned oracle. The same
artifact identity checks apply to both modes.

The current implemented scenario modules are:

- `C01-01` through `C01-04` for launch settings, project trust gating, offline/skill/extension flags, and workspace path semantics.
- `C02-01` through `C02-04` for text streaming and terminal metadata, serial/parallel tool continuation, provider failure/retry classification, cancellation, and context overflow.
- `C03-01` through `C03-04` for filesystem mutation and path forms, search ordering/context/truncation, shell lifecycle and cleanup, and image normalization.
- `C04-01` through `C04-03` for lazy materialization, interrupted assistant and dangling tool-pair repair, and direct native v4 reopen.
- `C04-05` for session navigation, labels, naming, resume, and fork behavior.
- `C04-06` for compaction, queues, abort, retry, and recovery reduction.
- `C05-01` through `C05-04` for model priority/routing, `models.json` custom routing and fake credentials, selection persistence across reopen, and provider protocol families (`fake-oauth`, Anthropic, OpenAI chat/responses, Google, Bedrock).
- `C06-01` through `C06-03` for default/restricted/custom/appended/forced prompt composition, context file precedence and trust independence, and skill/template discovery, collisions, invocation, and generation reload isolation.
- `C07-01` through `C07-05` for JS/TS extension loading, tool/command/agent/session hooks, standalone JS rejection, input/tool-result patches, custom entries/messages, extension provider registration, Node-hosted UI dialogs/widgets, reload/rollback/stale-context retirement, and RPC EOF/process-exit cleanup with secret-safe diagnostics.
- `C08-01` through `C08-07` for configured stdio/HTTP JSON/SSE MCP servers, path/header semantics, partial startup, exposure policy, schema projection, HTTP protocol/session/recovery/no-tool-replay/expiry/shutdown cleanup, OAuth login/storage/logout/refresh/crash recovery without token leakage, and dynamic extension MCP lifecycle.
- `C09-01` through `C09-03` for print final/error output, NDJSON ordering/terminal fields, RPC commands/correlation/queueing/dialogs/cancellation/EOF/signals/backpressure, and the Rust-only ACP stable-v1 `P` gate.
- `C10-01` through `C10-03` for Unix PTY fullscreen/main-screen modes, Unicode/IME composer input, `/model` selector, resize, terminal restoration, Node-hosted extension PTY, and standalone JS rejection.
- `C11-01` for failed preparation and ordered replacement transitions.
- `C11-02` for manager and ownership-tree close behavior.
- `C11-03` for dynamic mutation interleaving and generation cleanup.
- `C12-01` for standalone vs `@pi-rs/cli` Node host selection, stale/wrong-target/external `PI_RS_NATIVE_BINDING` checks, offline env restoration, and explicit JS extension parity.
- `C12-02` for unified `2.0.0` version authority, 6-target NAPI release matrix, Linux glibc `<= 2.36` Bookworm container, Release Please + OIDC publishing, and dual offline turn execution.

### Shard aggregation, baseline review, and acceptance reports

```bash
node scripts/check-legacy-pi-core.mjs finalize-shards --input <shards-dir> --output <aggregate-dir>
node scripts/check-legacy-pi-core.mjs report --run <aggregate-dir> --output <report.md>
node scripts/check-legacy-pi-core.mjs baseline-diff --oracle-receipt <receipt-dir> --expected-old-hash <sha256> --output <review-dir>
node scripts/check-legacy-pi-core.mjs promote-baseline --review <review-dir> --approval <approval.json>
```

Scenario applicability comes from `manifest.json`. Run the platform shard declared there and treat
every selected cell as requiring a terminal receipt.
