import { constants } from "node:fs";
import { mkdir, open, readdir, readFile } from "node:fs/promises";
import { join, resolve } from "node:path";

import { validateDivergenceCoverage } from "./divergences.mjs";
import { LEGACY_ORACLE_COMMIT, expandRequiredCells, validateManifest } from "./manifest.mjs";

const PLATFORMS = new Set(["linux", "macos", "windows"]);
const EVIDENCE_STATES = ["S", "O", "R", "D", "P", "Blocked", "Failed"];

export class ShardAggregationError extends Error {
  constructor(code, message) {
    super(message);
    this.name = "ShardAggregationError";
    this.code = code;
  }
}

function fail(code, message) {
  throw new ShardAggregationError(code, message);
}

function cellKey(cell) {
  return [cell.scenarioId, cell.variantId, cell.endpoint, cell.platform].join("/");
}

function stableNamedHashes(list) {
  if (!Array.isArray(list)) return [];
  return [...list]
    .map((item) => ({ name: String(item.name), sha256: String(item.sha256) }))
    .sort((a, b) => (a.name < b.name ? -1 : a.name > b.name ? 1 : 0));
}

function identityTuple(shard) {
  return JSON.stringify({
    rustCommit: shard.sources?.rust?.commit ?? null,
    legacyCommit: shard.sources?.legacy?.commit ?? null,
    manifestSha256: shard.manifestSha256 ?? null,
    fixtureHashes: stableNamedHashes(shard.fixtureHashes),
    driverHashes: stableNamedHashes(shard.driverHashes),
    runNonce: shard.runNonce ?? null,
  });
}

async function collectShardFiles(inputDir) {
  const entries = await readdir(inputDir, { withFileTypes: true });
  const files = [];
  for (const entry of entries) {
    const full = join(inputDir, entry.name);
    if (entry.isDirectory()) {
      const candidate = join(full, "shard-receipt.json");
      try {
        await readFile(candidate, "utf8");
        files.push(candidate);
      } catch {
        const alt = join(full, "index.json");
        try {
          await readFile(alt, "utf8");
          files.push(alt);
        } catch {
          // Ignore non-shard helper directories
        }
      }
    } else if (entry.isFile() && entry.name.endsWith(".json")) {
      files.push(full);
    }
  }
  return files.sort();
}

async function writeCreateOnlyJson(filePath, payload) {
  let handle;
  try {
    handle = await open(
      filePath,
      constants.O_CREAT | constants.O_EXCL | constants.O_WRONLY,
      0o600,
    );
    await handle.writeFile(`${JSON.stringify(payload, null, 2)}\n`, "utf8");
    await handle.sync();
  } catch (error) {
    if (error?.code === "EEXIST") {
      fail("ERR_SHARD_OUTPUT_EXISTS", `Aggregate index already exists at ${filePath}`);
    }
    throw error;
  } finally {
    await handle?.close();
  }
}

export async function finalizeShards({
  inputDir,
  outputDir,
  manifest,
  divergences = null,
  requiredCells = null,
}) {
  validateManifest(manifest);
  const expectedCells = requiredCells ?? expandRequiredCells(manifest);
  const expectedByKey = new Map(expectedCells.map((cell) => [cellKey(cell), cell]));

  const resolvedInput = resolve(inputDir);
  const resolvedOutput = resolve(outputDir);
  const shardFiles = await collectShardFiles(resolvedInput);
  if (shardFiles.length === 0) {
    fail("ERR_SHARD_EMPTY", `No shard receipts found under ${resolvedInput}`);
  }

  let referenceIdentity = null;
  let referenceShard = null;
  const seenCells = new Map();
  const platforms = new Set();
  const shardSummaries = [];

  for (const file of shardFiles) {
    const shard = JSON.parse(await readFile(file, "utf8"));
    if (shard.mode !== "formal") {
      fail("ERR_SHARD_STALE_MODE", `Shard ${file} has non-formal mode "${shard.mode}"`);
    }
    if (!PLATFORMS.has(shard.platform)) {
      fail("ERR_SHARD_MIXED_PLATFORM", `Shard ${file} has invalid platform "${shard.platform}"`);
    }
    if (shard.sources?.rust?.dirty !== false || shard.sources?.legacy?.dirty !== false) {
      fail("ERR_SHARD_IDENTITY", `Shard ${file} came from a dirty source worktree`);
    }
    if (shard.sources?.legacy?.commit !== LEGACY_ORACLE_COMMIT) {
      fail("ERR_SHARD_IDENTITY", `Shard ${file} does not match pinned legacy oracle commit`);
    }
    if (
      !shard.secretScan ||
      shard.secretScan.passed !== true ||
      (Array.isArray(shard.secretScan.findings) && shard.secretScan.findings.length > 0)
    ) {
      fail("ERR_SHARD_SECRET_FINDINGS", `Shard ${file} failed secret scan or reported findings`);
    }

    const currentIdentity = identityTuple(shard);
    if (referenceIdentity === null) {
      referenceIdentity = currentIdentity;
      referenceShard = shard;
    } else if (currentIdentity !== referenceIdentity) {
      fail("ERR_SHARD_IDENTITY", `Shard ${file} identity does not match the other shards`);
    }

    platforms.add(shard.platform);

    if (!Array.isArray(shard.cells)) {
      fail("ERR_SHARD_SCHEMA", `Shard ${file} is missing cells array`);
    }
    for (const entry of shard.cells) {
      if (!entry?.cell || entry.cell.platform !== shard.platform) {
        fail(
          "ERR_SHARD_MIXED_PLATFORM",
          `Shard ${file} (${shard.platform}) contains a cell for platform ${entry?.cell?.platform}`,
        );
      }
      const key = cellKey(entry.cell);
      if (seenCells.has(key)) {
        fail("ERR_SHARD_DUPLICATE_CELL", `Duplicate cell ${key} found across shards`);
      }
      if (!expectedByKey.has(key)) {
        fail("ERR_SHARD_UNDECLARED_CELL", `Undeclared cell ${key} in shard ${file}`);
      }
      seenCells.set(key, entry);
    }

    shardSummaries.push({
      runId: shard.runId ?? null,
      platform: shard.platform,
      cellCount: shard.cells.length,
    });
  }

  const missingCells = [];
  for (const key of expectedByKey.keys()) {
    if (!seenCells.has(key)) missingCells.push(key);
  }
  if (missingCells.length > 0) {
    fail(
      "ERR_SHARD_MISSING_CELLS",
      `Missing ${missingCells.length} required cells (first: ${missingCells[0]})`,
    );
  }

  const aggregatedCells = [...seenCells.values()];
  if (divergences) {
    validateDivergenceCoverage({ cells: aggregatedCells }, divergences);
  }

  const countsByState = Object.fromEntries(EVIDENCE_STATES.map((state) => [state, 0]));
  const countsByGroup = Object.create(null);
  const failedCells = [];
  const blockedCells = [];

  for (const entry of aggregatedCells) {
    countsByState[entry.state] = (countsByState[entry.state] ?? 0) + 1;
    const group = entry.cell.scenarioId.slice(0, 3);
    if (!countsByGroup[group]) {
      countsByGroup[group] = Object.fromEntries(EVIDENCE_STATES.map((state) => [state, 0]));
    }
    countsByGroup[group][entry.state] = (countsByGroup[group][entry.state] ?? 0) + 1;
    if (entry.state === "Failed") failedCells.push(cellKey(entry.cell));
    if (entry.state === "Blocked") blockedCells.push(cellKey(entry.cell));
  }

  const index = {
    schemaVersion: 1,
    mode: "formal",
    runNonce: referenceShard.runNonce,
    manifestSha256: referenceShard.manifestSha256,
    sources: referenceShard.sources,
    fixtureHashes: stableNamedHashes(referenceShard.fixtureHashes),
    driverHashes: stableNamedHashes(referenceShard.driverHashes),
    platforms: [...platforms].sort(),
    shards: shardSummaries,
    totalRequiredCells: expectedCells.length,
    observedCells: aggregatedCells.length,
    missingCells,
    failedCells,
    blockedCells,
    countsByState,
    countsByGroup,
    complete:
      missingCells.length === 0 &&
      failedCells.length === 0 &&
      blockedCells.length === 0 &&
      aggregatedCells.length === expectedCells.length,
    cells: aggregatedCells,
  };

  await mkdir(resolvedOutput, { recursive: true });
  await writeCreateOnlyJson(join(resolvedOutput, "run-index.json"), index);
  return index;
}
