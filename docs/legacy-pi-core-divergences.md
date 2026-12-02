# Legacy Pi Core Approved Product Divergences

This document summarizes the reviewed, schema-validated product divergences recorded in
[`conformance/legacy-pi-core/divergences.json`](../conformance/legacy-pi-core/divergences.json)
against the pinned Legacy Pi oracle (`earendil-works/pi@2126569de40d5595dd3f41f7af126001f04c1de0`).

Every active entry must cover exact manifest cells (`scenarioId/variantId/endpoint/platform`),
carry an owner, approval date/reference, documentation links, and regression test paths, and
cannot waive `Failed`, `Blocked`, or missing evidence.

## Active Divergences

| ID | Scenarios | Cells | Summary | Regression |
| --- | --- | ---: | --- | --- |
| `LPCD-0001` | `C07-01` | 5 | Standalone Rust binary runs native-only and rejects JS/TS extensions with `@pi-rs/cli` guidance. | `conformance/legacy-pi-core/test/C07-load-hooks.test.mjs` |
| `LPCD-0002` | `C09-03` | 5 | Additive `--acp` v1 JSON-RPC stdio server (`rust-acp`) with transient MCP, permissions, cancellation, and cleanup. | `conformance/legacy-pi-core/test/C09-acp.test.mjs` |
| `LPCD-0003` | `C10-03` | 5 | Standalone Rust TUI renders native UI directly and rejects interactive JS UI flags with `@pi-rs/cli` guidance. | `conformance/legacy-pi-core/test/C10_tui_test.py` |
| `LPCD-0004` | `C11-01` | 4 | Immutable generation preparation and atomic rollback on failed or concurrent transitions. | `conformance/legacy-pi-core/test/C11-lifecycle.test.mjs` |
| `LPCD-0005` | `C11-02` | 16 | Deterministic slot, tree, in-flight, and activated-unpublished candidate close semantics. | `conformance/legacy-pi-core/test/C11-lifecycle.test.mjs` |
| `LPCD-0006` | `C11-03` | 5 | Generation-serialized dynamic mutation interleaving and standalone resource cleanup. | `conformance/legacy-pi-core/test/C11-lifecycle.test.mjs` |
| `LPCD-0007` | `C12-01` | 9 | Standalone native CLI vs `@pi-rs/cli` Node host selection and strict `PI_RS_NATIVE_BINDING` checks. | `conformance/legacy-pi-core/test/C12-host-selection.test.mjs` |
| `LPCD-0008` | `C12-02` | 24 | Unified `2.0.0` Cargo/npm versioning, 6-target NAPI release matrix, Linux glibc `<= 2.36` Bookworm container, and Release Please + OIDC publishing. | `conformance/legacy-pi-core/test/C12-release.test.mjs`, `packages/pi/test/release.test.ts` |

Total manifest `product-divergence` (`P`) cells covered: **73 / 73**.
