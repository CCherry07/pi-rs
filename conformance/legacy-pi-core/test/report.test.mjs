import assert from "node:assert/strict";
import { mkdir, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

import { loadDivergences } from "../drivers/divergences.mjs";
import { LEGACY_ORACLE_COMMIT, expandRequiredCells, loadManifest } from "../drivers/manifest.mjs";
import { renderReport, writeReportFromRun } from "../drivers/report.mjs";

const repositoryRoot = resolve(fileURLToPath(new URL("../../..", import.meta.url)));
const manifestPath = join(repositoryRoot, "conformance", "legacy-pi-core", "manifest.json");
const divergencesPath = join(repositoryRoot, "conformance", "legacy-pi-core", "divergences.json");

function buildSyntheticRunIndex(manifest, overrides = {}) {
  const allCells = expandRequiredCells(manifest);
  const cells = allCells.map((cell) => ({
    cell,
    state: cell.acceptanceKind === "product-divergence" ? "P" : "D",
  }));
  const countsByState = { S: 0, O: 0, R: 0, D: 0, P: 0, Blocked: 0, Failed: 0 };
  const countsByGroup = {};
  for (const entry of cells) {
    countsByState[entry.state] += 1;
    const group = entry.cell.scenarioId.slice(0, 3);
    countsByGroup[group] ??= { S: 0, O: 0, R: 0, D: 0, P: 0, Blocked: 0, Failed: 0 };
    countsByGroup[group][entry.state] += 1;
  }
  return {
    schemaVersion: 1,
    mode: "formal",
    runNonce: "formal-nonce-2026-12-02",
    manifestSha256: "a".repeat(64),
    sources: {
      rust: { commit: "1".repeat(40), dirty: false },
      legacy: {
        commit: LEGACY_ORACLE_COMMIT,
        dirty: false,
        expectedCommit: LEGACY_ORACLE_COMMIT,
        matchesExpectedCommit: true,
      },
    },
    platforms: ["linux", "macos", "windows"],
    totalRequiredCells: allCells.length,
    observedCells: allCells.length,
    missingCells: [],
    failedCells: [],
    blockedCells: [],
    countsByState,
    countsByGroup,
    complete: true,
    cells,
    gatesNotRun: [],
    ...overrides,
  };
}

test("renderReport formats complete formal evidence with commits, counts, divergences, and zero percentages", async () => {
  const manifest = await loadManifest(manifestPath);
  const divergences = await loadDivergences(divergencesPath, manifest);
  const runIndex = buildSyntheticRunIndex(manifest);

  const md = renderReport(runIndex, divergences);
  assert.match(md, /Status:\s*\*\*COMPLETE\*\*/);
  assert.ok(md.includes("1".repeat(40)));
  assert.ok(md.includes(LEGACY_ORACLE_COMMIT));
  assert.ok(md.includes("a".repeat(64)));
  assert.match(md, /linux, macos, windows/);
  assert.match(md, /LPCD-0001/);
  assert.match(md, /LPCD-0008/);
  assert.match(md, /\| C01 \|/);
  assert.match(md, /\| C12 \|/);
  assert.equal(/\d+(?:\.\d+)?%/.test(md), false, "Report must never emit completion percentages");
});

test("renderReport marks incomplete runs INCOMPLETE and lists every missing, Failed, and Blocked cell", async () => {
  const manifest = await loadManifest(manifestPath);
  const divergences = await loadDivergences(divergencesPath, manifest);
  const incomplete = buildSyntheticRunIndex(manifest, {
    complete: false,
    observedCells: 848,
    missingCells: ["C12-02/release-version-consistency/rust-node/windows"],
    failedCells: ["C09-01/print-error-output/rust-standalone/linux"],
    blockedCells: ["C10-03/signal/rust-node/macos"],
    gatesNotRun: ["Windows native PTY shard"],
  });

  const md = renderReport(incomplete, divergences);
  assert.match(md, /Status:\s*\*\*INCOMPLETE\*\*/);
  assert.equal(/Status:\s*\*\*COMPLETE\*\*/.test(md), false);
  assert.ok(md.includes("C12-02/release-version-consistency/rust-node/windows"));
  assert.ok(md.includes("C09-01/print-error-output/rust-standalone/linux"));
  assert.ok(md.includes("C10-03/signal/rust-node/macos"));
  assert.ok(md.includes("Windows native PTY shard"));
  assert.equal(/\d+(?:\.\d+)?%/.test(md), false);
});

test("renderReport refuses COMPLETE status for dirty or non-formal runs and writeReportFromRun writes markdown", async () => {
  const manifest = await loadManifest(manifestPath);
  const divergences = await loadDivergences(divergencesPath, manifest);
  const dirtyRun = buildSyntheticRunIndex(manifest, {
    sources: {
      rust: { commit: "1".repeat(40), dirty: true },
      legacy: {
        commit: LEGACY_ORACLE_COMMIT,
        dirty: false,
        expectedCommit: LEGACY_ORACLE_COMMIT,
        matchesExpectedCommit: true,
      },
    },
  });
  const md = renderReport(dirtyRun, divergences);
  assert.match(md, /Status:\s*\*\*INCOMPLETE\*\*/);

  const work = await mkdtemp(join(tmpdir(), "pi-report-"));
  try {
    const runDir = join(work, "run");
    await mkdir(runDir, { recursive: true });
    await writeFile(join(runDir, "run-index.json"), JSON.stringify(buildSyntheticRunIndex(manifest)), "utf8");
    const outPath = join(work, "report.md");
    await writeReportFromRun({ runDir, outputPath: outPath, divergences });
    const written = await readFile(outPath, "utf8");
    assert.match(written, /Legacy Pi Core Conformance Report/);
    assert.match(written, /Status:\s*\*\*COMPLETE\*\*/);
  } finally {
    await rm(work, { recursive: true, force: true });
  }
});
