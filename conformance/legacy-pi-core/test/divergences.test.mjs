import assert from "node:assert/strict";
import { join, resolve } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

import {
  DivergenceError,
  loadDivergences,
  validateDivergenceCoverage,
  validateDivergenceRegister,
} from "../drivers/divergences.mjs";
import { expandRequiredCells, loadManifest } from "../drivers/manifest.mjs";

const repositoryRoot = resolve(fileURLToPath(new URL("../../..", import.meta.url)));
const manifestPath = join(repositoryRoot, "conformance", "legacy-pi-core", "manifest.json");
const registerPath = join(repositoryRoot, "conformance", "legacy-pi-core", "divergences.json");

function makeSampleEntry(overrides = {}) {
  return {
    id: "LPCD-0001",
    status: "active",
    cells: [
      {
        scenarioId: "C09-03",
        variantId: "acp-stable-v1-setup",
        endpoint: "rust-acp",
        platform: "linux",
      },
    ],
    legacyBehavior: "Legacy Pi has no ACP JSON-RPC stdio mode.",
    rustBehavior: "pi-rs provides additive --acp mode implementing ACP v1.",
    userConsequence: "ACP clients can drive pi-rs without affecting legacy RPC mode.",
    rationale: "Approved additive frontend capability documented in spec.",
    migrationGuidance: "Use --mode rpc for legacy parity or --acp for ACP v1 clients.",
    owner: "pi-rs-maintainers",
    approvalDate: "2026-11-28",
    approvalReference: "docs/superpowers/specs/2026-11-28-legacy-pi-core-scenario-conformance-design.md#c09-noninteractive-frontends",
    docsPaths: [
      "docs/superpowers/specs/2026-11-28-legacy-pi-core-scenario-conformance-design.md",
      "docs/legacy-pi-core-divergences.md",
    ],
    regressionPaths: [
      "conformance/legacy-pi-core/test/C09-acp.test.mjs",
    ],
    reopenConditions: "Reopen if Legacy Pi adopts ACP or if ACP v1 protocol breaks compatibility.",
    ...overrides,
  };
}

test("committed divergences.json loads cleanly and covers every manifest product-divergence cell exactly", async () => {
  const manifest = await loadManifest(manifestPath);
  const register = await loadDivergences(registerPath, manifest);
  const pCells = expandRequiredCells(manifest).filter(
    (cell) => cell.acceptanceKind === "product-divergence",
  );
  assert.ok(pCells.length > 0);
  const syntheticRun = {
    cells: pCells.map((cell) => ({
      cell,
      state: "P",
      disposition: { kind: "product-divergence" },
    })),
  };
  const coverage = validateDivergenceCoverage(syntheticRun, register);
  assert.equal(coverage.valid, true);
  assert.equal(coverage.coveredCount, pCells.length);
});

test("rejects missing approval, owner, regression, or docs fields", async () => {
  const manifest = await loadManifest(manifestPath);
  for (const field of [
    "owner",
    "approvalDate",
    "approvalReference",
    "docsPaths",
    "regressionPaths",
    "reopenConditions",
  ]) {
    const broken = makeSampleEntry({
      [field]: Array.isArray(makeSampleEntry()[field]) ? [] : "",
    });
    assert.throws(
      () => validateDivergenceRegister({ schemaVersion: 1, entries: [broken] }, manifest),
      DivergenceError,
    );
  }
});

test("rejects wildcard cell selectors and cells not declared in manifest", async () => {
  const manifest = await loadManifest(manifestPath);
  const wildcardEntry = makeSampleEntry({
    cells: [
      {
        scenarioId: "C09-03",
        variantId: "*",
        endpoint: "rust-acp",
        platform: "linux",
      },
    ],
  });
  assert.throws(
    () => validateDivergenceRegister({ schemaVersion: 1, entries: [wildcardEntry] }, manifest),
    /wildcard|not declared/i,
  );

  const undeclaredCell = makeSampleEntry({
    cells: [
      {
        scenarioId: "C09-03",
        variantId: "does-not-exist",
        endpoint: "rust-acp",
        platform: "linux",
      },
    ],
  });
  assert.throws(
    () => validateDivergenceRegister({ schemaVersion: 1, entries: [undeclaredCell] }, manifest),
    /not declared/i,
  );
});

test("rejects overlapping active entries and expired or reopened entries", async () => {
  const manifest = await loadManifest(manifestPath);
  const first = makeSampleEntry({ id: "LPCD-0001" });
  const second = makeSampleEntry({ id: "LPCD-0002" });
  assert.throws(
    () => validateDivergenceRegister({ schemaVersion: 1, entries: [first, second] }, manifest),
    /overlap/i,
  );

  const expired = makeSampleEntry({ expiresAt: "2020-01-01" });
  const expiredRegister = validateDivergenceRegister(
    { schemaVersion: 1, entries: [expired] },
    manifest,
  );
  assert.throws(
    () =>
      validateDivergenceCoverage(
        {
          cells: [
            {
              cell: {
                scenarioId: "C09-03",
                variantId: "acp-stable-v1-setup",
                endpoint: "rust-acp",
                platform: "linux",
                acceptanceKind: "product-divergence",
              },
              state: "P",
            },
          ],
        },
        expiredRegister,
        { now: new Date("2026-12-02T00:00:00Z") },
      ),
    /expired|no active divergence/i,
  );

  const reopened = makeSampleEntry({ status: "reopened" });
  const reopenedRegister = validateDivergenceRegister(
    { schemaVersion: 1, entries: [reopened] },
    manifest,
  );
  assert.throws(
    () =>
      validateDivergenceCoverage(
        {
          cells: [
            {
              cell: {
                scenarioId: "C09-03",
                variantId: "acp-stable-v1-setup",
                endpoint: "rust-acp",
                platform: "linux",
                acceptanceKind: "product-divergence",
              },
              state: "P",
            },
          ],
        },
        reopenedRegister,
      ),
    /no active divergence/i,
  );
});

test("rejects P receipt without exact coverage and refuses to waive Failed or Blocked cells", async () => {
  const manifest = await loadManifest(manifestPath);
  const register = validateDivergenceRegister(
    { schemaVersion: 1, entries: [makeSampleEntry()] },
    manifest,
  );

  // Uncovered P receipt
  assert.throws(
    () =>
      validateDivergenceCoverage(
        {
          cells: [
            {
              cell: {
                scenarioId: "C09-03",
                variantId: "acp-cleanup",
                endpoint: "rust-acp",
                platform: "linux",
                acceptanceKind: "product-divergence",
              },
              state: "P",
            },
          ],
        },
        register,
      ),
    /no active divergence/i,
  );

  // Divergence cannot waive Failed or Blocked
  for (const state of ["Failed", "Blocked"]) {
    assert.throws(
      () =>
        validateDivergenceCoverage(
          {
            cells: [
              {
                cell: {
                  scenarioId: "C09-03",
                  variantId: "acp-stable-v1-setup",
                  endpoint: "rust-acp",
                  platform: "linux",
                  acceptanceKind: "product-divergence",
                },
                state,
              },
            ],
          },
          register,
        ),
      /cannot waive/i,
    );
  }
});
