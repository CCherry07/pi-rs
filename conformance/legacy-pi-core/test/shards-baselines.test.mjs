import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { mkdir, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

import {
  BaselineReviewError,
  createBaselineDiff,
  promoteBaseline,
} from "../drivers/baseline-review.mjs";
import { loadDivergences } from "../drivers/divergences.mjs";
import { LEGACY_ORACLE_COMMIT, expandRequiredCells, loadManifest } from "../drivers/manifest.mjs";
import { ShardAggregationError, finalizeShards } from "../drivers/shards.mjs";

const repositoryRoot = resolve(fileURLToPath(new URL("../../..", import.meta.url)));
const manifestPath = join(repositoryRoot, "conformance", "legacy-pi-core", "manifest.json");
const divergencesPath = join(repositoryRoot, "conformance", "legacy-pi-core", "divergences.json");

const SHA_A = "a".repeat(64);
const SHA_B = "b".repeat(64);
const SHA_C = "c".repeat(64);
const RUST_COMMIT = "1".repeat(40);
const OTHER_RUST_COMMIT = "2".repeat(40);

function sha256(text) {
  return createHash("sha256").update(text).digest("hex");
}

function buildShard({ platform, cells, overrides = {} }) {
  return {
    schemaVersion: 1,
    mode: "formal",
    runId: `formal-${platform}`,
    runNonce: "nonce-2026-12-02-001",
    platform,
    manifestSha256: SHA_A,
    fixtureHashes: [{ name: "conformance/legacy-pi-core/fixtures/provider-script.mjs", sha256: SHA_B }],
    driverHashes: [{ name: "conformance/legacy-pi-core/drivers/run.mjs", sha256: SHA_C }],
    sources: {
      rust: { commit: RUST_COMMIT, dirty: false },
      legacy: {
        commit: LEGACY_ORACLE_COMMIT,
        dirty: false,
        expectedCommit: LEGACY_ORACLE_COMMIT,
        matchesExpectedCommit: true,
      },
    },
    secretScan: { passed: true, findings: [] },
    cells: cells.map((cell) => ({
      cell,
      state: cell.acceptanceKind === "product-divergence" ? "P" : "D",
      disposition: {
        kind: cell.acceptanceKind === "product-divergence" ? "product-divergence" : "dual-match",
      },
    })),
    ...overrides,
  };
}

async function writePlatformShards(rootDir, manifest, mutator = () => {}) {
  const allCells = expandRequiredCells(manifest);
  const byPlatform = new Map();
  for (const cell of allCells) {
    const list = byPlatform.get(cell.platform) ?? [];
    list.push(cell);
    byPlatform.set(cell.platform, list);
  }
  for (const [platform, cells] of byPlatform) {
    const shard = buildShard({ platform, cells });
    mutator(shard, platform);
    const dir = join(rootDir, `shard-${platform}`);
    await mkdir(dir, { recursive: true });
    await writeFile(join(dir, "shard-receipt.json"), JSON.stringify(shard, null, 2), "utf8");
  }
}

test("finalizeShards accepts matching Linux/macOS/Windows shards and writes create-only run index", async () => {
  const manifest = await loadManifest(manifestPath);
  const divergences = await loadDivergences(divergencesPath, manifest);
  const work = await mkdtemp(join(tmpdir(), "pi-shards-ok-"));
  try {
    const inputDir = join(work, "shards");
    const outputDir = join(work, "aggregate");
    await writePlatformShards(inputDir, manifest);

    const index = await finalizeShards({
      inputDir,
      outputDir,
      manifest,
      divergences,
    });
    assert.equal(index.complete, true);
    assert.equal(index.totalRequiredCells, 851);
    assert.equal(index.countsByState.D + index.countsByState.P, 851);
    assert.equal(index.countsByState.Failed, 0);
    assert.equal(index.countsByState.Blocked, 0);
    assert.deepEqual(index.platforms, ["linux", "macos", "windows"]);

    // Create-only: re-running into same outputDir fails rather than overwriting.
    await assert.rejects(
      () => finalizeShards({ inputDir, outputDir, manifest, divergences }),
      (err) => err instanceof ShardAggregationError && err.code === "ERR_SHARD_OUTPUT_EXISTS",
    );
  } finally {
    await rm(work, { recursive: true, force: true });
  }
});

test("finalizeShards rejects mutated rust commit, legacy commit, manifest hash, fixture hash, driver hash, or run nonce", async () => {
  const manifest = await loadManifest(manifestPath);
  const mutations = [
    ["rustCommit", (s, p) => { if (p === "macos") s.sources.rust.commit = OTHER_RUST_COMMIT; }],
    ["legacyCommit", (s, p) => { if (p === "macos") s.sources.legacy.commit = OTHER_RUST_COMMIT; }],
    ["manifestSha256", (s, p) => { if (p === "windows") s.manifestSha256 = SHA_B; }],
    ["fixtureHashes", (s, p) => { if (p === "windows") s.fixtureHashes[0].sha256 = SHA_A; }],
    ["driverHashes", (s, p) => { if (p === "linux") s.driverHashes[0].sha256 = SHA_A; }],
    ["runNonce", (s, p) => { if (p === "macos") s.runNonce = "nonce-different"; }],
  ];

  for (const [label, mutate] of mutations) {
    const work = await mkdtemp(join(tmpdir(), `pi-shards-${label}-`));
    try {
      const inputDir = join(work, "shards");
      const outputDir = join(work, "aggregate");
      await writePlatformShards(inputDir, manifest, mutate);
      await assert.rejects(
        () => finalizeShards({ inputDir, outputDir, manifest }),
        (err) => err instanceof ShardAggregationError && err.code === "ERR_SHARD_IDENTITY",
        `Expected identity mismatch rejection for ${label}`,
      );
    } finally {
      await rm(work, { recursive: true, force: true });
    }
  }
});

test("finalizeShards rejects duplicate cells, missing cells, mixed platforms, stale captures, and secret-scan findings", async () => {
  const manifest = await loadManifest(manifestPath);

  // Missing cell
  {
    const work = await mkdtemp(join(tmpdir(), "pi-shards-missing-"));
    try {
      await writePlatformShards(join(work, "shards"), manifest, (s, p) => {
        if (p === "windows") s.cells.pop();
      });
      await assert.rejects(
        () => finalizeShards({ inputDir: join(work, "shards"), outputDir: join(work, "out"), manifest }),
        (err) => err instanceof ShardAggregationError && err.code === "ERR_SHARD_MISSING_CELLS",
      );
    } finally {
      await rm(work, { recursive: true, force: true });
    }
  }

  // Duplicate cell
  {
    const work = await mkdtemp(join(tmpdir(), "pi-shards-dup-"));
    try {
      await writePlatformShards(join(work, "shards"), manifest, (s, p) => {
        if (p === "linux") s.cells.push(s.cells[0]);
      });
      await assert.rejects(
        () => finalizeShards({ inputDir: join(work, "shards"), outputDir: join(work, "out"), manifest }),
        (err) => err instanceof ShardAggregationError && err.code === "ERR_SHARD_DUPLICATE_CELL",
      );
    } finally {
      await rm(work, { recursive: true, force: true });
    }
  }

  // Mixed platform inside one shard
  {
    const work = await mkdtemp(join(tmpdir(), "pi-shards-mixed-"));
    try {
      await writePlatformShards(join(work, "shards"), manifest, (s, p) => {
        if (p === "macos") s.cells[0] = { ...s.cells[0], cell: { ...s.cells[0].cell, platform: "linux" } };
      });
      await assert.rejects(
        () => finalizeShards({ inputDir: join(work, "shards"), outputDir: join(work, "out"), manifest }),
        (err) => err instanceof ShardAggregationError && err.code === "ERR_SHARD_MIXED_PLATFORM",
      );
    } finally {
      await rm(work, { recursive: true, force: true });
    }
  }

  // Stale / non-formal capture
  {
    const work = await mkdtemp(join(tmpdir(), "pi-shards-stale-"));
    try {
      await writePlatformShards(join(work, "shards"), manifest, (s, p) => {
        if (p === "linux") s.mode = "baseline";
      });
      await assert.rejects(
        () => finalizeShards({ inputDir: join(work, "shards"), outputDir: join(work, "out"), manifest }),
        (err) => err instanceof ShardAggregationError && err.code === "ERR_SHARD_STALE_MODE",
      );
    } finally {
      await rm(work, { recursive: true, force: true });
    }
  }

  // Secret-scan finding in a passing shard
  {
    const work = await mkdtemp(join(tmpdir(), "pi-shards-secret-"));
    try {
      await writePlatformShards(join(work, "shards"), manifest, (s, p) => {
        if (p === "linux") s.secretScan = { passed: false, findings: ["sk-leaked-fixture-token"] };
      });
      await assert.rejects(
        () => finalizeShards({ inputDir: join(work, "shards"), outputDir: join(work, "out"), manifest }),
        (err) => err instanceof ShardAggregationError && err.code === "ERR_SHARD_SECRET_FINDINGS",
      );
    } finally {
      await rm(work, { recursive: true, force: true });
    }
  }
});

test("baseline-diff and promote-baseline enforce expected old hash, exact cell approval, no-op detection, and manual-only promotion", async () => {
  const work = await mkdtemp(join(tmpdir(), "pi-baseline-review-"));
  try {
    const baselineDir = join(work, "baselines");
    const receiptDir = join(work, "oracle-receipt");
    const reviewDir = join(work, "baseline-review");
    await mkdir(baselineDir, { recursive: true });
    await mkdir(join(receiptDir, "raw"), { recursive: true });
    await mkdir(join(receiptDir, "semantic"), { recursive: true });

    const targetFile = "C02-01--linux.semantic.json";
    const oldSemantic = JSON.stringify({ exitCode: 0, text: "old-output" }, null, 2) + "\n";
    const newSemantic = JSON.stringify({ exitCode: 0, text: "new-output" }, null, 2) + "\n";
    const oldHash = sha256(oldSemantic);
    const newHash = sha256(newSemantic);
    const cellKey = "C02-01/basic-turn/legacy-node/linux";

    await writeFile(join(baselineDir, targetFile), oldSemantic, "utf8");
    await writeFile(join(receiptDir, "raw", "C02-01--linux.raw.log"), "raw legacy trace\n", "utf8");
    await writeFile(join(receiptDir, "semantic", targetFile), newSemantic, "utf8");
    await writeFile(
      join(receiptDir, "receipt.json"),
      JSON.stringify({
        mode: "capture",
        targetBaselineFile: targetFile,
        semanticPath: `semantic/${targetFile}`,
        rawPath: "raw/C02-01--linux.raw.log",
        cells: [cellKey],
      }),
      "utf8",
    );

    // Must not write review bundle inside baselines/.
    await assert.rejects(
      () =>
        createBaselineDiff({
          oracleReceiptDir: receiptDir,
          baselineDir,
          expectedOldHash: oldHash,
          outputDir: join(baselineDir, "nested-review"),
        }),
      (err) => err instanceof BaselineReviewError && err.code === "ERR_BASELINE_REVIEW_PATH",
    );

    // Wrong expectedOldHash fails.
    await assert.rejects(
      () =>
        createBaselineDiff({
          oracleReceiptDir: receiptDir,
          baselineDir,
          expectedOldHash: SHA_B,
          outputDir: reviewDir,
        }),
      (err) => err instanceof BaselineReviewError && err.code === "ERR_BASELINE_OLD_HASH",
    );

    // Valid diff succeeds and preserves old/new raw + semantic artifacts.
    const review = await createBaselineDiff({
      oracleReceiptDir: receiptDir,
      baselineDir,
      expectedOldHash: oldHash,
      outputDir: reviewDir,
    });
    assert.equal(review.changed, true);
    assert.equal(review.noOp, false);
    assert.equal(review.expectedOldHash, oldHash);
    assert.equal(review.newSemanticSha256, newHash);

    // Automatic promotion from capture/formal is forbidden.
    const approvalPath = join(work, "approval.json");
    await writeFile(
      approvalPath,
      JSON.stringify({
        approvedBy: "maintainer@example.test",
        approvedAt: "2026-12-02",
        expectedOldHash: oldHash,
        expectedNewHash: newHash,
        cells: [cellKey],
      }),
      "utf8",
    );
    await assert.rejects(
      () => promoteBaseline({ reviewDir, approvalPath, baselineDir, sourceMode: "formal" }),
      (err) => err instanceof BaselineReviewError && err.code === "ERR_BASELINE_MANUAL_ONLY",
    );

    // Wildcard cell approval is rejected.
    const badApprovalPath = join(work, "bad-approval.json");
    await writeFile(
      badApprovalPath,
      JSON.stringify({
        approvedBy: "maintainer@example.test",
        approvedAt: "2026-12-02",
        expectedOldHash: oldHash,
        expectedNewHash: newHash,
        cells: ["C02-01/*"],
      }),
      "utf8",
    );
    await assert.rejects(
      () => promoteBaseline({ reviewDir, approvalPath: badApprovalPath, baselineDir }),
      (err) => err instanceof BaselineReviewError && err.code === "ERR_BASELINE_APPROVAL",
    );

    // Valid promotion copies reviewed semantic file and preserves raw receipt.
    const promoted = await promoteBaseline({ reviewDir, approvalPath, baselineDir });
    assert.equal(promoted.promoted, true);
    assert.equal(await readFile(join(baselineDir, targetFile), "utf8"), newSemantic);
    assert.equal(await readFile(join(receiptDir, "raw", "C02-01--linux.raw.log"), "utf8"), "raw legacy trace\n");

    // Re-running stale promotion detects concurrent/already-changed baseline hash.
    await assert.rejects(
      () => promoteBaseline({ reviewDir, approvalPath, baselineDir }),
      (err) => err instanceof BaselineReviewError && err.code === "ERR_BASELINE_CONFLICT",
    );

    // No-op diff when baseline already matches newSemantic.
    const noOpReviewDir = join(work, "noop-review");
    const noOpReview = await createBaselineDiff({
      oracleReceiptDir: receiptDir,
      baselineDir,
      expectedOldHash: newHash,
      outputDir: noOpReviewDir,
    });
    assert.equal(noOpReview.changed, false);
    assert.equal(noOpReview.noOp, true);
    const noOpApproval = join(work, "noop-approval.json");
    await writeFile(
      noOpApproval,
      JSON.stringify({
        approvedBy: "maintainer@example.test",
        approvedAt: "2026-12-02",
        expectedOldHash: newHash,
        expectedNewHash: newHash,
        cells: [cellKey],
      }),
      "utf8",
    );
    const noOpPromote = await promoteBaseline({
      reviewDir: noOpReviewDir,
      approvalPath: noOpApproval,
      baselineDir,
    });
    assert.equal(noOpPromote.promoted, false);
    assert.equal(noOpPromote.noOp, true);
  } finally {
    await rm(work, { recursive: true, force: true });
  }
});
