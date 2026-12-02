# Legacy Pi Core Conformance Evidence

This document summarizes the 47-definition, 851-cell Legacy Pi Core-Scenario Conformance
program comparing `pi-rs` against the pinned Legacy Pi oracle
(`earendil-works/pi@2126569de40d5595dd3f41f7af126001f04c1de0`).

## Program Architecture

- **Binding manifest:** [`conformance/legacy-pi-core/manifest.json`](../conformance/legacy-pi-core/manifest.json)
  declares all 47 scenario definitions (`C01-01` through `C12-02`) and expands deterministically
  to **851 required cells** across `legacy-node`, `rust-standalone`, `rust-node`, and `rust-acp`
  on `linux`, `macos`, and `windows`.
- **Approved product divergences:** [`conformance/legacy-pi-core/divergences.json`](../conformance/legacy-pi-core/divergences.json)
  and [`docs/legacy-pi-core-divergences.md`](./legacy-pi-core-divergences.md) cover all **73**
  manifest-declared `product-divergence` (`P`) cells (`LPCD-0001` through `LPCD-0008`) with zero
  wildcards and zero waivers for `Failed` or `Blocked` cells.
- **Canonical product version:** `2.0.0` unified across `.release-please-manifest.json`,
  `Cargo.toml`, `Cargo.lock`, `packages/pi/package.json`, and `packages/pi/package-lock.json`.
- **Routine PR CI:** `.github/workflows/ci.yml` (`conformance-harness` job) validates the
  manifest, divergence register, shard aggregation, baseline review safeguards, network sandbox,
  report renderer, all 47 scenario suites, and Unix PTY TUI tests on every PR.
- **Formal cross-platform workflow:** `.github/workflows/legacy-core-conformance.yml`
  (`workflow_dispatch`) checks out the exact pinned Legacy Pi SHA, builds Legacy offline and
  builds Rust + `@pi-rs/cli` from one candidate commit, runs Linux/macOS/Windows shards with
  scrubbed offline loopback-only controls, and aggregates immutable receipts via `finalize-shards`.

## Generating a Formal Acceptance Report

After a clean-commit cross-platform formal run produces matching shard receipts:

```bash
node scripts/check-legacy-pi-core.mjs finalize-shards \
  --input .eval/project-checks/legacy-pi-core/shards \
  --output .eval/project-checks/legacy-pi-core/formal-aggregate

node scripts/check-legacy-pi-core.mjs report \
  --run .eval/project-checks/legacy-pi-core/formal-aggregate \
  --output .eval/project-checks/legacy-pi-core/formal-aggregate/report.md
```

The report renderer (`conformance/legacy-pi-core/drivers/report.mjs`) prints exact source
commits, manifest SHA-256, platform coverage, evidence counts by state and scenario group, every
missing/Failed/Blocked cell, and active `LPCD-####` divergence references without emitting a
single completion percentage.

## Historical Oracle References

Existing focused conformance tracks retain their original oracle revisions:

- [`docs/prompt-conformance.md`](./prompt-conformance.md)
- [`docs/tool-test-conformance.md`](./tool-test-conformance.md)
- [`docs/rpc-conformance.md`](./rpc-conformance.md)
- [`docs/mcp-post-auth-gap-matrix.md`](./mcp-post-auth-gap-matrix.md)
