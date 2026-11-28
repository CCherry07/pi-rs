#!/usr/bin/env node

import { createHash } from "node:crypto";
import { constants } from "node:fs";
import {
  lstat,
  mkdir,
  open,
  readFile,
  realpath,
  rm,
} from "node:fs/promises";
import {
  basename,
  dirname,
  isAbsolute,
  join,
  relative,
  resolve,
  sep,
} from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

import { resolveArtifacts, sha256File } from "./artifacts.mjs";
import { createLegacyDriver } from "./legacy.mjs";
import { expandRequiredCells, loadManifest, LEGACY_ORACLE_COMMIT } from "./manifest.mjs";
import { applyDeclaredNormalizers, compareScenarioCell } from "../normalize/index.mjs";
import { runProductScenario } from "./product.mjs";
import { ProcessRegistry } from "./process-registry.mjs";
import {
  finalizeRunIndex,
  writeCellReceipt,
  writeRawArtifact,
} from "./receipt.mjs";
import { createRustNodeDriver } from "./rust-node.mjs";
import { createRustStandaloneDriver } from "./rust-standalone.mjs";
import { createScenarioSandbox } from "./sandbox.mjs";

const MODE_NAMES = new Set(["baseline", "capture", "formal"]);
const PRODUCT_MODES = new Set(["print", "json", "rpc"]);
const PRODUCT_ENDPOINTS = new Set(["legacy-node", "rust-standalone", "rust-node"]);
const PLATFORM = process.platform === "darwin"
  ? "macos"
  : process.platform === "win32"
    ? "windows"
    : "linux";
const SHA256_PATTERN = /^[0-9a-f]{64}$/u;
const PORTABLE_TOKEN = /^[A-Za-z0-9][A-Za-z0-9._-]*$/u;
const noFollow = constants.O_NOFOLLOW ?? 0;
const COMMON_OPTION_KEYS = Object.freeze([
  "runId",
  "runDirectory",
  "sandboxRoot",
  "cases",
  "drivers",
  "requiredCells",
  "artifacts",
  "manifestSha256",
  "fixtureHashes",
  "driverHashes",
]);

export class RunModeError extends Error {
  constructor(code, message, options) {
    super(message, options);
    this.name = "RunModeError";
    this.code = code;
  }
}

function fail(code, message, cause) {
  throw new RunModeError(code, message, cause === undefined ? undefined : { cause });
}

function isPlainObject(value) {
  if (value === null || typeof value !== "object" || Array.isArray(value)) return false;
  const prototype = Object.getPrototypeOf(value);
  return prototype === Object.prototype || prototype === null;
}

function codeUnitCompare(left, right) {
  if (left < right) return -1;
  if (left > right) return 1;
  return 0;
}

function deepFreeze(value) {
  if (value !== null && typeof value === "object" && !Object.isFrozen(value)) {
    for (const child of Object.values(value)) deepFreeze(child);
    Object.freeze(value);
  }
  return value;
}

function copyJson(value, label = "value") {
  const seen = new Set();
  function copy(current, path) {
    if (current === null || typeof current === "string" || typeof current === "boolean") return current;
    if (typeof current === "number") {
      if (!Number.isFinite(current)) fail("ERR_RUN_INPUT", `${label}${path} must use finite JSON numbers`);
      return current;
    }
    if (typeof current !== "object" || seen.has(current)) {
      fail("ERR_RUN_INPUT", `${label}${path} must contain independent JSON data`);
    }
    seen.add(current);
    if (Array.isArray(current)) return current.map((entry, index) => copy(entry, `${path}/${index}`));
    if (!isPlainObject(current)) fail("ERR_RUN_INPUT", `${label}${path} must contain JSON objects`);
    return Object.fromEntries(
      Object.keys(current).map((key) => [key, copy(current[key], `${path}/${key}`)]),
    );
  }
  return copy(value, "");
}

function sameJson(left, right) {
  return JSON.stringify(left) === JSON.stringify(right);
}

function cellKey(cell) {
  return [cell.scenarioId, cell.variantId, cell.endpoint, cell.platform].join("/");
}

function cohortKey(cell) {
  return [cell.scenarioId, cell.variantId, cell.platform].join("/");
}

function safeName(value) {
  return encodeURIComponent(value).replaceAll("%", "_");
}

function evidenceStem(cell) {
  return [cell.scenarioId, cell.variantId, cell.endpoint, cell.platform]
    .map(safeName)
    .join("--");
}

function validateExactProperties(value, allowed, label) {
  if (!isPlainObject(value)) fail("ERR_RUN_INPUT", `${label} must be an object`);
  const allowedSet = new Set(allowed);
  const extra = Object.keys(value).find((key) => !allowedSet.has(key));
  if (extra !== undefined) fail("ERR_RUN_INPUT", `${label} has unknown property ${extra}`);
  const missing = allowed.find((key) => !Object.hasOwn(value, key));
  if (missing !== undefined) fail("ERR_RUN_INPUT", `${label} is missing property ${missing}`);
}

function validateCell(value, label) {
  validateExactProperties(
    value,
    ["scenarioId", "variantId", "endpoint", "platform", "acceptanceKind"],
    label,
  );
  const cell = {};
  for (const key of ["scenarioId", "variantId", "endpoint", "platform", "acceptanceKind"]) {
    if (typeof value[key] !== "string" || value[key].length === 0) {
      fail("ERR_RUN_CELL", `${label}.${key} must be a non-empty string`);
    }
    cell[key] = value[key];
  }
  if (!PRODUCT_ENDPOINTS.has(cell.endpoint) && cell.endpoint !== "rust-acp") {
    fail("ERR_RUN_CELL", `${label}.endpoint is unsupported`);
  }
  if (!new Set(["linux", "macos", "windows"]).has(cell.platform)) {
    fail("ERR_RUN_PLATFORM", `${label}.platform is unsupported`);
  }
  if (cell.acceptanceKind !== "dual" && cell.acceptanceKind !== "product-divergence") {
    fail("ERR_RUN_CELL", `${label}.acceptanceKind is unsupported`);
  }
  return Object.freeze(cell);
}

function validateRequiredCells(value) {
  if (!Array.isArray(value) || value.length === 0) {
    fail("ERR_RUN_COVERAGE", "requiredCells must be a non-empty array");
  }
  const cells = value.map((cell, index) => validateCell(cell, `requiredCells[${index}]`));
  const keys = new Set();
  for (const cell of cells) {
    const key = cellKey(cell);
    if (keys.has(key)) fail("ERR_RUN_COVERAGE", `requiredCells contains duplicate cell ${key}`);
    keys.add(key);
  }
  if (cells.some(({ platform }) => platform !== cells[0].platform)) {
    fail("ERR_RUN_PLATFORM", "One run must use exactly one platform shard");
  }
  return cells;
}

function validateNamedHashes(value, label) {
  if (!Array.isArray(value) || value.length === 0) {
    fail("ERR_RUN_INPUT", `${label} must be a non-empty array`);
  }
  const seen = new Set();
  return value.map((entry, index) => {
    validateExactProperties(entry, ["name", "sha256"], `${label}[${index}]`);
    if (typeof entry.name !== "string" || entry.name.length === 0 || entry.name.startsWith("/")) {
      fail("ERR_RUN_INPUT", `${label}[${index}].name must be repository-relative`);
    }
    if (!SHA256_PATTERN.test(entry.sha256)) {
      fail("ERR_RUN_INPUT", `${label}[${index}].sha256 is invalid`);
    }
    if (seen.has(entry.name)) fail("ERR_RUN_INPUT", `${label} contains duplicate name ${entry.name}`);
    seen.add(entry.name);
    return Object.freeze({ name: entry.name, sha256: entry.sha256 });
  }).sort((left, right) => codeUnitCompare(left.name, right.name));
}

function validateArtifacts(artifacts, mode) {
  if (!isPlainObject(artifacts)) fail("ERR_RUN_ARTIFACTS", "A complete verified ArtifactSet is required");
  if (!isPlainObject(artifacts.legacy) || !isPlainObject(artifacts.rust)) {
    fail("ERR_RUN_ARTIFACTS", "ArtifactSet source identities are missing");
  }
  if (mode === "capture" || mode === "formal") {
    const legacy = artifacts.legacy;
    if (
      legacy.commit !== LEGACY_ORACLE_COMMIT ||
      legacy.expectedCommit !== LEGACY_ORACLE_COMMIT ||
      legacy.matchesExpectedCommit !== true ||
      legacy.dirty !== false
    ) {
      fail("ERR_RUN_PROVENANCE", "Live oracle execution requires the exact clean pinned Legacy source");
    }
  }
  if (mode === "formal" && artifacts.rust.dirty !== false) {
    fail("ERR_RUN_PROVENANCE", "Formal execution requires clean Rust source provenance");
  }
}

function validateScenario(value, label) {
  if (!isPlainObject(value)) fail("ERR_RUN_INPUT", `${label} must be an object`);
  const allowed = new Set([
    "cell",
    "mode",
    "arguments",
    "environment",
    "stdin",
    "timeoutMs",
    "maxOutputBytes",
    "signal",
    "prepare",
    "normalizers",
    "normalizerContext",
    "comparisonContract",
    "regressionReference",
    "project",
  ]);
  const extra = Object.keys(value).find((key) => !allowed.has(key));
  if (extra !== undefined) fail("ERR_RUN_INPUT", `${label} has unknown property ${extra}`);
  const cell = validateCell(value.cell, `${label}.cell`);
  if (!PRODUCT_MODES.has(value.mode)) {
    fail("ERR_RUN_MODE", `${label}.mode requires print, json, or rpc transport`);
  }
  if (!Array.isArray(value.normalizers)) fail("ERR_RUN_INPUT", `${label}.normalizers must be an array`);
  const normalizers = [...value.normalizers];
  if (normalizers.some((name) => typeof name !== "string")) {
    fail("ERR_RUN_INPUT", `${label}.normalizers must contain strings`);
  }
  const normalizerContext = copyJson(value.normalizerContext ?? {}, `${label}.normalizerContext`);
  try {
    applyDeclaredNormalizers([], normalizers, normalizerContext);
  } catch (error) {
    fail("ERR_RUN_NORMALIZER", error instanceof Error ? error.message : "Invalid normalizer declaration", error);
  }
  if (typeof value.project !== "function") fail("ERR_RUN_INPUT", `${label}.project must be a function`);
  return Object.freeze({
    source: value,
    cell,
    mode: value.mode,
    normalizers: Object.freeze(normalizers),
    normalizerContext: deepFreeze(normalizerContext),
    comparisonContract: deepFreeze(copyJson(value.comparisonContract ?? {}, `${label}.comparisonContract`)),
    regressionReference: value.regressionReference,
  });
}

function validateCases(value, mode) {
  if (!Array.isArray(value) || value.length === 0) fail("ERR_RUN_COVERAGE", "cases must be a non-empty array");
  const scenariosByCell = new Map();
  const cases = value.map((entry, caseIndex) => {
    validateExactProperties(entry, ["scenarios"], `cases[${caseIndex}]`);
    if (!Array.isArray(entry.scenarios) || entry.scenarios.length === 0) {
      fail("ERR_RUN_COVERAGE", `cases[${caseIndex}].scenarios must be a non-empty array`);
    }
    const scenarios = entry.scenarios.map((scenario, scenarioIndex) =>
      validateScenario(scenario, `cases[${caseIndex}].scenarios[${scenarioIndex}]`));
    const first = scenarios[0].cell;
    if (scenarios.some(({ cell }) => cohortKey(cell) !== cohortKey(first))) {
      fail("ERR_RUN_COVERAGE", "Every case must describe one exact scenario, variant, and platform");
    }
    const endpointSet = new Set();
    for (const scenario of scenarios) {
      if (endpointSet.has(scenario.cell.endpoint)) {
        fail("ERR_RUN_COVERAGE", `Case contains duplicate endpoint ${scenario.cell.endpoint}`);
      }
      endpointSet.add(scenario.cell.endpoint);
      const key = cellKey(scenario.cell);
      if (scenariosByCell.has(key)) fail("ERR_RUN_COVERAGE", `Cases contain duplicate cell ${key}`);
      scenariosByCell.set(key, scenario);
    }
    if (scenarios.some(({ cell }) => cell.acceptanceKind !== "dual" || cell.endpoint === "rust-acp")) {
      fail("ERR_RUN_CELL", "Task 6 run modes do not reroute ACP or product-divergence cells");
    }
    const legacyCount = scenarios.filter(({ cell }) => cell.endpoint === "legacy-node").length;
    const rustCount = scenarios.filter(({ cell }) => cell.endpoint.startsWith("rust-")).length;
    if (mode === "baseline" && (legacyCount !== 0 || rustCount < 1)) {
      fail("ERR_RUN_COVERAGE", "Baseline cases require only applicable non-ACP Rust endpoints");
    }
    if (mode === "capture" && (legacyCount !== 1 || rustCount !== 0)) {
      fail("ERR_RUN_COVERAGE", "Capture cases require exactly the Legacy endpoint");
    }
    if (mode === "formal" && (legacyCount !== 1 || rustCount < 1)) {
      fail("ERR_RUN_COVERAGE", "Formal cases require Legacy and every selected non-ACP Rust endpoint");
    }
    const canonicalNormalizers = scenarios[0].normalizers;
    if (scenarios.some(({ normalizers }) => !sameJson(normalizers, canonicalNormalizers))) {
      fail("ERR_RUN_NORMALIZER", "All endpoints in a case must declare the same normalizer names");
    }
    return Object.freeze({ scenarios: Object.freeze(scenarios) });
  });
  return { cases: Object.freeze(cases), scenariosByCell };
}

function validateDrivers(value, scenariosByCell) {
  if (!isPlainObject(value)) fail("ERR_RUN_DRIVER", "drivers must be an endpoint-keyed object");
  for (const scenario of scenariosByCell.values()) {
    const driver = value[scenario.cell.endpoint];
    if (driver === undefined || driver.endpoint !== scenario.cell.endpoint) {
      fail("ERR_RUN_DRIVER", `Missing concrete driver for ${scenario.cell.endpoint}`);
    }
  }
  return value;
}

function validateFreshPath(value, label) {
  if (typeof value !== "string" || !isAbsolute(value)) {
    fail("ERR_RUN_PATH", `${label} must be an explicit absolute path`);
  }
  return resolve(value);
}

async function prospectiveCanonicalPath(path) {
  const tail = [];
  let current = path;
  while (true) {
    try {
      const status = await lstat(current);
      if (status.isSymbolicLink()) fail("ERR_RUN_PATH", "Run paths cannot traverse symlinks");
      const canonical = await realpath(current);
      return resolve(canonical, ...tail.reverse());
    } catch (error) {
      if (error instanceof RunModeError) throw error;
      if (error?.code !== "ENOENT") fail("ERR_RUN_PATH", "Run path identity could not be verified", error);
      const parent = dirname(current);
      if (parent === current) fail("ERR_RUN_PATH", "Run path has no accessible ancestor");
      tail.push(basename(current));
      current = parent;
    }
  }
}

function isContained(root, candidate) {
  const child = relative(root, candidate);
  return child === "" || (!isAbsolute(child) && child !== ".." && !child.startsWith(`..${sep}`));
}

async function assertFreshAndDistinct(runDirectory, sandboxRoot, protectedRoot) {
  const [runIdentity, sandboxIdentity, protectedIdentity] = await Promise.all([
    prospectiveCanonicalPath(runDirectory),
    prospectiveCanonicalPath(sandboxRoot),
    protectedRoot === undefined ? undefined : prospectiveCanonicalPath(protectedRoot),
  ]);
  if (runIdentity === sandboxIdentity || isContained(runIdentity, sandboxIdentity) || isContained(sandboxIdentity, runIdentity)) {
    fail("ERR_RUN_PATH", "Run evidence and sandbox paths must be physically distinct");
  }
  if (
    protectedIdentity !== undefined &&
    (runIdentity === protectedIdentity ||
      isContained(protectedIdentity, runIdentity) ||
      isContained(runIdentity, protectedIdentity))
  ) {
    fail("ERR_RUN_PATH", "Run output must be physically distinct from checked-in baselines");
  }
  for (const [path, label] of [[runDirectory, "runDirectory"], [sandboxRoot, "sandboxRoot"]]) {
    try {
      await lstat(path);
      fail("ERR_RUN_FRESHNESS", `${label} must name a fresh path with no stale evidence`);
    } catch (error) {
      if (error instanceof RunModeError) throw error;
      if (error?.code !== "ENOENT") fail("ERR_RUN_PATH", `${label} could not be checked`, error);
    }
  }
}

function normalizeOptions(mode, options) {
  if (!MODE_NAMES.has(mode)) fail("ERR_RUN_MODE", "Unknown run mode");
  const allowed = mode === "baseline" ? [...COMMON_OPTION_KEYS, "oracle"] : COMMON_OPTION_KEYS;
  validateExactProperties(options, allowed, `${mode} options`);
  if (typeof options.runId !== "string" || !PORTABLE_TOKEN.test(options.runId)) {
    fail("ERR_RUN_INPUT", "runId must be a portable non-empty token");
  }
  const runDirectory = validateFreshPath(options.runDirectory, "runDirectory");
  const sandboxRoot = validateFreshPath(options.sandboxRoot, "sandboxRoot");
  const requiredCells = validateRequiredCells(options.requiredCells);
  const { cases, scenariosByCell } = validateCases(options.cases, mode);
  if (requiredCells[0].platform !== PLATFORM) {
    fail("ERR_RUN_PLATFORM", "Selected cells are not applicable to the current host platform");
  }
  const requiredKeys = new Set(requiredCells.map(cellKey));
  if (requiredKeys.size !== scenariosByCell.size) {
    fail("ERR_RUN_COVERAGE", "requiredCells must exactly match the selected scenarios");
  }
  for (const key of requiredKeys) {
    if (!scenariosByCell.has(key)) fail("ERR_RUN_COVERAGE", "requiredCells contains an extra or missing cell");
  }
  validateArtifacts(options.artifacts, mode);
  if (!SHA256_PATTERN.test(options.manifestSha256)) fail("ERR_RUN_INPUT", "manifestSha256 is invalid");
  const fixtureHashes = validateNamedHashes(options.fixtureHashes, "fixtureHashes");
  const driverHashes = validateNamedHashes(options.driverHashes, "driverHashes");
  const drivers = validateDrivers(options.drivers, scenariosByCell);
  if (mode === "baseline") {
    for (const scenario of scenariosByCell.values()) {
      if (typeof scenario.regressionReference !== "string" || scenario.regressionReference.length === 0) {
        fail("ERR_RUN_INPUT", "Baseline Rust scenarios require an owning regression reference");
      }
    }
  }
  return {
    mode,
    runId: options.runId,
    runDirectory,
    sandboxRoot,
    cases,
    scenariosByCell,
    drivers,
    requiredCells,
    artifacts: options.artifacts,
    manifestSha256: options.manifestSha256,
    fixtureHashes,
    driverHashes,
    oracle: options.oracle,
  };
}

function validateRelativeOraclePath(value) {
  if (
    typeof value !== "string" ||
    value.length === 0 ||
    value.includes("\\") ||
    value.startsWith("/") ||
    value.split("/").some((part) => part === "" || part === "." || part === "..")
  ) {
    fail("ERR_RUN_ORACLE", "Oracle path must use canonical root-relative POSIX syntax");
  }
  return value;
}

async function readStableOracle(oracle) {
  validateExactProperties(oracle, ["root", "path", "sha256"], "baseline oracle");
  if (typeof oracle.root !== "string" || !isAbsolute(oracle.root)) {
    fail("ERR_RUN_ORACLE", "Oracle root must be an explicit absolute path");
  }
  if (!SHA256_PATTERN.test(oracle.sha256)) fail("ERR_RUN_ORACLE", "Oracle SHA-256 is invalid");
  const canonicalRoot = await realpath(oracle.root).catch((error) =>
    fail("ERR_RUN_ORACLE", "Oracle root is unavailable", error));
  const rootStatus = await lstat(oracle.root).catch((error) =>
    fail("ERR_RUN_ORACLE", "Oracle root is unavailable", error));
  if (canonicalRoot !== resolve(oracle.root) || rootStatus.isSymbolicLink() || !rootStatus.isDirectory()) {
    fail("ERR_RUN_ORACLE", "Oracle root must be canonical and non-symlinked");
  }
  const path = validateRelativeOraclePath(oracle.path);
  let current = canonicalRoot;
  const parts = path.split("/");
  for (const part of parts) {
    current = join(current, part);
    const status = await lstat(current).catch((error) =>
      fail("ERR_RUN_ORACLE", "Oracle capture is unavailable", error));
    if (status.isSymbolicLink()) fail("ERR_RUN_ORACLE", "Oracle capture cannot traverse symlinks");
  }
  const canonicalPath = await realpath(current).catch((error) =>
    fail("ERR_RUN_ORACLE", "Oracle capture is unavailable", error));
  if (!isContained(canonicalRoot, canonicalPath)) fail("ERR_RUN_ORACLE", "Oracle capture escaped its root");
  const handle = await open(canonicalPath, constants.O_RDONLY | noFollow).catch((error) =>
    fail("ERR_RUN_ORACLE", "Oracle capture could not be opened safely", error));
  let contents;
  try {
    const before = await handle.stat({ bigint: true });
    if (!before.isFile()) fail("ERR_RUN_ORACLE", "Oracle capture must be a regular file");
    contents = await handle.readFile();
    const after = await handle.stat({ bigint: true });
    if (
      before.dev !== after.dev ||
      before.ino !== after.ino ||
      before.size !== after.size ||
      before.mtimeNs !== after.mtimeNs ||
      before.ctimeNs !== after.ctimeNs
    ) {
      fail("ERR_RUN_ORACLE", "Oracle capture changed while being read");
    }
  } finally {
    await handle.close();
  }
  const digest = createHash("sha256").update(contents).digest("hex");
  if (digest !== oracle.sha256) fail("ERR_RUN_ORACLE", "Oracle capture does not match its reviewed SHA-256");
  let value;
  try {
    value = JSON.parse(contents.toString("utf8"));
  } catch (error) {
    fail("ERR_RUN_ORACLE", "Oracle capture must contain valid JSON", error);
  }
  return { root: canonicalRoot, path, sha256: digest, value };
}

function validateCaptureBundle(value, options) {
  validateExactProperties(
    value,
    [
      "schemaVersion",
      "kind",
      "captureRunId",
      "manifestSha256",
      "fixtureHashes",
      "driverHashes",
      "legacy",
      "captures",
    ],
    "oracle capture",
  );
  if (value.schemaVersion !== 1 || value.kind !== "legacy-pi-core-oracle-capture") {
    fail("ERR_RUN_ORACLE", "Oracle capture has an unsupported type or schema version");
  }
  if (typeof value.captureRunId !== "string" || value.captureRunId.length === 0) {
    fail("ERR_RUN_ORACLE", "Oracle capture run identity is missing");
  }
  if (value.manifestSha256 !== options.manifestSha256) {
    fail("ERR_RUN_ORACLE", "Oracle capture manifest hash does not match this run");
  }
  const fixtureHashes = validateNamedHashes(value.fixtureHashes, "oracle fixtureHashes");
  const driverHashes = validateNamedHashes(value.driverHashes, "oracle driverHashes");
  if (!sameJson(fixtureHashes, options.fixtureHashes) || !sameJson(driverHashes, options.driverHashes)) {
    fail("ERR_RUN_ORACLE", "Oracle capture fixture or driver hashes do not match this run");
  }
  validateExactProperties(value.legacy, ["commit", "dirty"], "oracle legacy provenance");
  if (value.legacy.commit !== LEGACY_ORACLE_COMMIT || value.legacy.dirty !== false) {
    fail("ERR_RUN_ORACLE", "Oracle capture does not prove exact clean pinned Legacy provenance");
  }
  if (!Array.isArray(value.captures) || value.captures.length === 0) {
    fail("ERR_RUN_ORACLE", "Oracle capture must contain semantic captures");
  }
  const captures = new Map();
  for (const [index, entry] of value.captures.entries()) {
    validateExactProperties(
      entry,
      ["cell", "mode", "protocol", "presentation", "normalizers", "normalizerContext", "semantic"],
      `oracle captures[${index}]`,
    );
    const cell = validateCell(entry.cell, `oracle captures[${index}].cell`);
    if (cell.endpoint !== "legacy-node" || cell.acceptanceKind !== "dual") {
      fail("ERR_RUN_ORACLE", "Oracle captures must identify Legacy dual cells");
    }
    if (!PRODUCT_MODES.has(entry.mode)) fail("ERR_RUN_ORACLE", "Oracle capture mode is unsupported");
    if (typeof entry.protocol !== "string" || typeof entry.presentation !== "string") {
      fail("ERR_RUN_ORACLE", "Oracle protocol and presentation descriptors are required");
    }
    if (!Array.isArray(entry.normalizers) || entry.normalizers.some((name) => typeof name !== "string")) {
      fail("ERR_RUN_ORACLE", "Oracle normalizers must be a string array");
    }
    const capture = deepFreeze({
      cell,
      mode: entry.mode,
      protocol: entry.protocol,
      presentation: entry.presentation,
      normalizers: Object.freeze([...entry.normalizers]),
      normalizerContext: deepFreeze(copyJson(entry.normalizerContext, "oracle normalizerContext")),
      semantic: deepFreeze(copyJson(entry.semantic, "oracle semantic")),
    });
    const key = cohortKey(cell);
    if (captures.has(key)) fail("ERR_RUN_ORACLE", `Oracle capture contains duplicate cohort ${key}`);
    captures.set(key, capture);
  }
  return captures;
}

function healthyResult(result) {
  return (
    result.outcome.status === "exited" &&
    result.outcome.exitCode === 0 &&
    result.outcome.signal === null &&
    result.stdoutTruncated === false &&
    result.stderrTruncated === false
  );
}

function blockedResult(result) {
  return (
    result.outcome.status === "timeout" ||
    result.outcome.status === "cancelled" ||
    result.stdoutTruncated ||
    result.stderrTruncated
  );
}

async function publishExecution(options, scenario, result, normalized) {
  const stem = evidenceStem(scenario.cell);
  const stdout = await writeRawArtifact({
    runDirectory: options.runDirectory,
    path: `raw/${stem}.stdout.bin`,
    data: Buffer.from(result.stdout),
  });
  const stderr = await writeRawArtifact({
    runDirectory: options.runDirectory,
    path: `raw/${stem}.stderr.bin`,
    data: Buffer.from(result.stderr),
  });
  const processResult = await writeRawArtifact({
    runDirectory: options.runDirectory,
    path: `raw/${stem}.process.json`,
    data: `${JSON.stringify(result, null, 2)}\n`,
  });
  const raw = [
    { endpoint: scenario.cell.endpoint, kind: "stdout", path: stdout.path },
    { endpoint: scenario.cell.endpoint, kind: "stderr", path: stderr.path },
    { endpoint: scenario.cell.endpoint, kind: "process-result", path: processResult.path },
  ];
  const semantic = [];
  if (normalized !== undefined) {
    const published = await writeRawArtifact({
      runDirectory: options.runDirectory,
      path: `semantic/${stem}.normalized.json`,
      data: `${JSON.stringify(normalized, null, 2)}\n`,
    });
    semantic.push({
      endpoint: scenario.cell.endpoint,
      kind: "normalized",
      path: published.path,
    });
  }
  return { raw, semantic };
}

async function publishComparison(options, scenario, comparison) {
  const stem = evidenceStem(scenario.cell);
  const published = await writeRawArtifact({
    runDirectory: options.runDirectory,
    path: `semantic/${stem}.comparison.json`,
    data: `${JSON.stringify(comparison, null, 2)}\n`,
  });
  return {
    endpoint: scenario.cell.endpoint,
    kind: "comparison",
    path: published.path,
  };
}

async function executeScenario(options, scenario) {
  const registry = new ProcessRegistry();
  const sandbox = await createScenarioSandbox({
    root: options.sandboxRoot,
    cellKey: cellKey(scenario.cell),
  });
  try {
    const result = await runProductScenario(
      options.drivers[scenario.cell.endpoint],
      scenario.source,
      sandbox,
      registry,
    );
    let normalized;
    if (healthyResult(result)) {
      let projected;
      try {
        projected = await scenario.source.project(result);
      } catch (error) {
        fail("ERR_RUN_PROJECTOR", "Scenario semantic projector failed", error);
      }
      try {
        normalized = applyDeclaredNormalizers(
          projected,
          scenario.normalizers,
          scenario.normalizerContext,
        );
      } catch (error) {
        fail("ERR_RUN_NORMALIZER", "Scenario normalization failed", error);
      }
    }
    const evidence = await publishExecution(options, scenario, result, normalized);
    return { scenario, result, normalized, evidence };
  } finally {
    try {
      await registry.closeAll("scenario execution complete");
    } finally {
      await sandbox.dispose();
    }
  }
}

function disposition(state, scenario, reason) {
  if (state === "O") return { kind: "oracle-executed" };
  if (state === "R") {
    return { kind: "rust-regression", regressionReference: scenario.regressionReference };
  }
  if (state === "D") return { kind: "dual-product" };
  if (state === "Failed") return { kind: "failed", reason: reason ?? "semantic output differs" };
  return {
    kind: "blocked",
    reason: reason ?? "complete product output could not be observed",
    unblockAction: "rerun the exact cell with an available bounded product transport",
  };
}

async function publishReceipts(options, cells) {
  for (const entry of cells) {
    await writeCellReceipt({
      runDirectory: options.runDirectory,
      requiredCells: options.requiredCells,
      artifacts: options.artifacts,
      receipt: {
        runId: options.runId,
        mode: options.mode,
        cell: entry.cell,
        scenarioGroup: entry.cell.scenarioId.slice(0, 3),
        manifestSha256: options.manifestSha256,
        fixtureHashes: options.fixtureHashes,
        driverHashes: options.driverHashes,
        evidence: entry.evidence,
        state: entry.state,
        disposition: entry.disposition,
      },
    });
  }
  return finalizeRunIndex({
    runDirectory: options.runDirectory,
    requiredCells: options.requiredCells,
    artifacts: options.artifacts,
  });
}

function resultCell(entry) {
  const result = {
    cell: { ...entry.cell },
    state: entry.state,
    disposition: copyJson(entry.disposition),
  };
  if (entry.comparison !== undefined) result.comparison = copyJson(entry.comparison);
  return result;
}

async function prepareRun(mode, rawOptions) {
  const options = normalizeOptions(mode, rawOptions);
  let oracle;
  if (mode === "baseline") {
    oracle = await readStableOracle(options.oracle);
    options.oracleRoot = oracle.root;
    options.oraclePath = oracle.path;
    options.oracleSha256 = oracle.sha256;
    options.oracleCaptures = validateCaptureBundle(oracle.value, options);
    for (const case_ of options.cases) {
      const first = case_.scenarios[0];
      const capture = options.oracleCaptures.get(cohortKey(first.cell));
      if (capture === undefined) fail("ERR_RUN_ORACLE", `Oracle capture is missing ${cohortKey(first.cell)}`);
      if (!sameJson(capture.normalizers, first.normalizers)) {
        fail("ERR_RUN_ORACLE", "Oracle capture normalizers do not match the selected scenario");
      }
      if (capture.mode !== first.mode) fail("ERR_RUN_ORACLE", "Oracle capture mode does not match the selected scenario");
    }
  }
  await assertFreshAndDistinct(
    options.runDirectory,
    options.sandboxRoot,
    mode === "baseline" ? oracle.root : undefined,
  );
  return options;
}

/**
 * Compare current Rust products to one reviewed, hash-bound checked-in Legacy capture.
 */
export async function runBaseline(rawOptions) {
  const options = await prepareRun("baseline", rawOptions);
  const cells = [];
  try {
    for (const case_ of options.cases) {
      const oracle = options.oracleCaptures.get(cohortKey(case_.scenarios[0].cell));
      for (const scenario of case_.scenarios) {
        const execution = await executeScenario(options, scenario);
        const baselineReference = await writeRawArtifact({
          runDirectory: options.runDirectory,
          path: `semantic/${evidenceStem(scenario.cell)}.baseline-reference.json`,
          data: `${JSON.stringify({
            kind: "baseline-reference",
            captureKind: "legacy-pi-core-oracle-capture",
            capturePath: options.oraclePath,
            captureSha256: options.oracleSha256,
            legacyCell: oracle.cell,
          }, null, 2)}\n`,
        });
        execution.evidence.semantic.push({
          endpoint: scenario.cell.endpoint,
          kind: "baseline-reference",
          path: baselineReference.path,
        });
        let state;
        let comparison;
        let reason;
        if (blockedResult(execution.result)) {
          state = "Blocked";
          reason = "Rust product output was incomplete or unavailable";
        } else if (!healthyResult(execution.result)) {
          state = "Failed";
          reason = "Rust product exited without a complete successful result";
        } else {
          comparison = compareScenarioCell(
            oracle.semantic,
            execution.normalized,
            scenario.comparisonContract,
          );
          execution.evidence.semantic.push(await publishComparison(options, scenario, comparison));
          state = comparison.equal ? "R" : "Failed";
          reason = comparison.equal ? undefined : "Rust semantic output differs from the reviewed oracle";
        }
        const cell = {
          cell: scenario.cell,
          scenario,
          state,
          disposition: disposition(state, scenario, reason),
          evidence: execution.evidence,
          comparison,
        };
        cells.push(cell);
      }
    }
    let index;
    if (cells.every(({ state }) => state !== "Failed")) {
      index = await publishReceipts(options, cells);
    }
    return deepFreeze({
      mode: "baseline",
      runId: options.runId,
      cells: cells.map(resultCell),
      ...(index === undefined ? {} : { index }),
    });
  } finally {
    await rm(options.sandboxRoot, { recursive: true, force: true });
  }
}

function captureEntry(execution) {
  return {
    cell: execution.scenario.cell,
    mode: execution.result.mode,
    protocol: execution.result.protocol,
    presentation: execution.result.presentation,
    normalizers: execution.scenario.normalizers,
    normalizerContext: execution.scenario.normalizerContext,
    semantic: execution.normalized,
  };
}

/**
 * Execute only the exact clean pinned Legacy product and publish run-local O evidence.
 */
export async function captureOracle(rawOptions) {
  const options = await prepareRun("capture", rawOptions);
  const executions = [];
  try {
    for (const case_ of options.cases) {
      executions.push(await executeScenario(options, case_.scenarios[0]));
    }
    const allHealthy = executions.every(({ result }) => healthyResult(result));
    let oracleCapture;
    if (allHealthy) {
      const bundle = {
        schemaVersion: 1,
        kind: "legacy-pi-core-oracle-capture",
        captureRunId: options.runId,
        manifestSha256: options.manifestSha256,
        fixtureHashes: options.fixtureHashes,
        driverHashes: options.driverHashes,
        legacy: {
          commit: options.artifacts.legacy.commit,
          dirty: options.artifacts.legacy.dirty,
        },
        captures: executions.map(captureEntry),
      };
      oracleCapture = await writeRawArtifact({
        runDirectory: options.runDirectory,
        path: "semantic/oracle-capture.json",
        data: `${JSON.stringify(bundle, null, 2)}\n`,
      });
    }
    const cells = [];
    for (const execution of executions) {
      const state = healthyResult(execution.result) ? "O" : "Blocked";
      if (oracleCapture !== undefined) {
        execution.evidence.semantic.push({
          endpoint: "legacy-node",
          kind: "oracle-capture",
          path: oracleCapture.path,
        });
      }
      cells.push({
        cell: execution.scenario.cell,
        scenario: execution.scenario,
        state,
        disposition: disposition(
          state,
          execution.scenario,
          state === "Blocked" ? "Legacy oracle output was incomplete or unavailable" : undefined,
        ),
        evidence: execution.evidence,
      });
    }
    const index = await publishReceipts(options, cells);
    return deepFreeze({
      mode: "capture",
      runId: options.runId,
      cells: cells.map(resultCell),
      index,
      ...(oracleCapture === undefined ? {} : { oracleCapture }),
    });
  } finally {
    await rm(options.sandboxRoot, { recursive: true, force: true });
  }
}

/**
 * Execute fresh Legacy and every selected non-ACP Rust endpoint in one run.
 */
export async function runFormal(rawOptions) {
  const options = await prepareRun("formal", rawOptions);
  const cells = [];
  try {
    for (const case_ of options.cases) {
      const executions = [];
      for (const scenario of case_.scenarios) executions.push(await executeScenario(options, scenario));
      const legacy = executions.find(({ scenario }) => scenario.cell.endpoint === "legacy-node");
      const rust = executions.filter(({ scenario }) => scenario.cell.endpoint !== "legacy-node");
      const evidence = {
        raw: executions.flatMap((execution) => execution.evidence.raw),
        semantic: executions.flatMap((execution) => execution.evidence.semantic),
      };
      const hasBlocked = executions.some(({ result }) => blockedResult(result));
      const hasFailedProcess = executions.some(({ result }) => !healthyResult(result) && !blockedResult(result));
      const comparisons = new Map();
      let allEqual = !hasBlocked && !hasFailedProcess;
      if (allEqual) {
        for (const execution of rust) {
          const comparison = compareScenarioCell(
            legacy.normalized,
            execution.normalized,
            execution.scenario.comparisonContract,
          );
          comparisons.set(execution.scenario.cell.endpoint, comparison);
          evidence.semantic.push(await publishComparison(options, execution.scenario, comparison));
          allEqual &&= comparison.equal;
        }
      }
      const state = hasBlocked ? "Blocked" : allEqual ? "D" : "Failed";
      const reason = hasBlocked
        ? "A required formal product output was incomplete or unavailable"
        : hasFailedProcess
          ? "A required formal product exited without a complete successful result"
          : allEqual
            ? undefined
            : "Fresh Legacy and Rust semantic output differ";
      for (const execution of executions) {
        cells.push({
          cell: execution.scenario.cell,
          scenario: execution.scenario,
          state,
          disposition: disposition(state, execution.scenario, reason),
          evidence,
          comparison: comparisons.get(execution.scenario.cell.endpoint),
        });
      }
    }
    const index = await publishReceipts(options, cells);
    return deepFreeze({
      mode: "formal",
      runId: options.runId,
      cells: cells.map(resultCell),
      index,
    });
  } finally {
    await rm(options.sandboxRoot, { recursive: true, force: true });
  }
}

function parseCli(arguments_) {
  if (arguments_.length === 0 || !MODE_NAMES.has(arguments_[0])) {
    fail("ERR_RUN_CLI", "First argument must be baseline, capture, or formal");
  }
  const mode = arguments_[0];
  const values = Object.create(null);
  const allowed = new Set([
    "--manifest",
    "--legacy-dir",
    "--rust-cli",
    "--node-cli",
    "--native-binding",
    "--scenario",
    "--receipt-dir",
  ]);
  for (let index = 1; index < arguments_.length; index += 1) {
    const option = arguments_[index];
    if (!allowed.has(option)) fail("ERR_RUN_CLI", `unknown argument ${option}`);
    const value = arguments_[index + 1];
    if (value === undefined || value.startsWith("--")) fail("ERR_RUN_CLI", `${option} requires a value`);
    if (Object.hasOwn(values, option)) fail("ERR_RUN_CLI", `duplicate argument ${option}`);
    values[option] = value;
    index += 1;
  }
  return { mode, values };
}

function blockedCli(mode, reason, unblockAction) {
  process.stdout.write(`${JSON.stringify({
    mode,
    state: "Blocked",
    disposition: { kind: "blocked", reason, unblockAction },
  })}\n`);
  return 2;
}

async function cliMain(arguments_) {
  const { mode, values } = parseCli(arguments_);
  const commonRequired = ["--manifest", "--scenario", "--receipt-dir"];
  const artifactRequired = ["--legacy-dir", "--rust-cli", "--node-cli", "--native-binding"];
  const missingCommon = commonRequired.filter((name) => !Object.hasOwn(values, name));
  if (missingCommon.length > 0) {
    fail("ERR_RUN_CLI", `missing required argument ${missingCommon[0]}`);
  }
  const missingArtifacts = artifactRequired.filter((name) => !Object.hasOwn(values, name));
  if (missingArtifacts.length > 0) {
    return blockedCli(
      mode,
      "complete verified receipt artifact prerequisites are missing",
      "provide --legacy-dir, --rust-cli, --node-cli, and --native-binding",
    );
  }

  const repositoryRoot = resolve(fileURLToPath(new URL("../../../..", import.meta.url)));
  const manifestPath = resolve(values["--manifest"]);
  const manifest = await loadManifest(manifestPath);
  const scenarioDefinition = manifest.scenarios.find(({ id }) => id === values["--scenario"]);
  if (scenarioDefinition === undefined) fail("ERR_RUN_CLI", "requested scenario is not declared by the manifest");
  const artifacts = await resolveArtifacts({
    repositoryRoot,
    legacyDir: values["--legacy-dir"],
    rustCli: values["--rust-cli"],
    nodeCli: values["--node-cli"],
    nativeBinding: values["--native-binding"],
    formal: mode === "formal",
  });
  const drivers = {
    "legacy-node": await createLegacyDriver({ legacyDir: artifacts.legacyDir }),
    "rust-standalone": await createRustStandaloneDriver({
      repositoryRoot: artifacts.repositoryRoot,
      rustCli: artifacts.rustCli,
    }),
    "rust-node": await createRustNodeDriver({
      repositoryRoot: artifacts.repositoryRoot,
      nodeCli: artifacts.nodeCli,
      nativeBinding: artifacts.nativeBinding,
    }),
  };
  const moduleUrl = new URL(`../scenarios/${scenarioDefinition.id}.mjs`, import.meta.url);
  let scenarioModule;
  try {
    scenarioModule = await import(moduleUrl);
  } catch (error) {
    return blockedCli(
      mode,
      "the declared scenario implementation is unavailable",
      "add the scenario module with its createScenario(cell) contract",
    );
  }
  const exportName = scenarioDefinition.id.replaceAll("-", "_");
  const definition = scenarioModule[exportName];
  if (!isPlainObject(definition) || typeof definition.createScenario !== "function") {
    return blockedCli(
      mode,
      "the declared scenario implementation does not expose createScenario(cell)",
      "implement the Task 6 scenario construction contract",
    );
  }
  const allCells = expandRequiredCells(manifest).filter(
    (cell) => cell.scenarioId === scenarioDefinition.id && cell.platform === PLATFORM,
  );
  const selectedCells = allCells.filter((cell) => {
    if (cell.endpoint === "rust-acp") return false;
    if (mode === "baseline") return cell.endpoint !== "legacy-node";
    if (mode === "capture") return cell.endpoint === "legacy-node";
    return true;
  });
  if (selectedCells.length === 0) {
    return blockedCli(
      mode,
      "the requested scenario has no applicable cells on this platform",
      "run the declared platform shard",
    );
  }
  const scenarioValues = await Promise.all(
    selectedCells.map((cell) => definition.createScenario({ cell: { ...cell }, mode })),
  );
  const byCohort = new Map();
  for (const scenario of scenarioValues) {
    const key = cohortKey(scenario.cell);
    const values_ = byCohort.get(key) ?? [];
    values_.push(scenario);
    byCohort.set(key, values_);
  }
  const fixtureHashes = await Promise.all(
    scenarioDefinition.fixtures.map(async (name) => {
      const path = `conformance/legacy-pi-core/fixtures/${name}.mjs`;
      return { name: path, sha256: await sha256File(join(repositoryRoot, ...path.split("/"))) };
    }),
  );
  const driverPath = `conformance/legacy-pi-core/drivers/${scenarioDefinition.driver}.mjs`;
  const driverHashes = [{
    name: driverPath,
    sha256: await sha256File(join(repositoryRoot, ...driverPath.split("/"))),
  }];
  const runDirectory = resolve(values["--receipt-dir"]);
  const options = {
    runId: basename(runDirectory),
    runDirectory,
    sandboxRoot: `${runDirectory}.sandboxes`,
    cases: [...byCohort.values()].map((scenarios) => ({ scenarios })),
    drivers,
    requiredCells: selectedCells,
    artifacts,
    manifestSha256: await sha256File(manifestPath),
    fixtureHashes,
    driverHashes,
  };
  let result;
  if (mode === "baseline") {
    const oracle = definition.oracle?.[PLATFORM];
    if (!isPlainObject(oracle)) {
      return blockedCli(
        mode,
        "the scenario has no reviewed hash-bound baseline for this platform",
        "review a capture and declare its path and SHA-256 in the scenario module",
      );
    }
    result = await runBaseline({
      ...options,
      oracle: {
        root: resolve(fileURLToPath(new URL("../baselines", import.meta.url))),
        path: oracle.path,
        sha256: oracle.sha256,
      },
    });
  } else if (mode === "capture") {
    result = await captureOracle(options);
  } else {
    result = await runFormal(options);
  }
  process.stdout.write(`${JSON.stringify(result)}\n`);
  return result.cells.some(({ state }) => state === "Failed" || state === "Blocked") ? 1 : 0;
}

const executedDirectly = process.argv[1] !== undefined && import.meta.url === pathToFileURL(process.argv[1]).href;
if (executedDirectly) {
  try {
    process.exitCode = await cliMain(process.argv.slice(2));
  } catch (error) {
    const message = error instanceof RunModeError
      ? error.message
      : "legacy Pi core runner failed closed";
    process.stderr.write(`run.mjs: ${message}\n`);
    process.exitCode = 2;
  }
}
