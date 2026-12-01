#!/usr/bin/env node

import { createHash } from "node:crypto";
import { constants } from "node:fs";
import {
  lstat,
  mkdtemp,
  open,
  realpath,
  rename,
  rm,
  unlink,
} from "node:fs/promises";
import {
  basename,
  dirname,
  isAbsolute,
  join,
  posix,
  relative,
  resolve,
  sep,
  win32,
} from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

import { applyDeclaredNormalizers, compareScenarioCell } from "../normalize/index.mjs";
import { resolveArtifacts, sha256File } from "./artifacts.mjs";
import { createLegacyDriver } from "./legacy.mjs";
import {
  expandRequiredCells,
  LEGACY_ORACLE_COMMIT,
  loadManifest,
  validateManifest,
} from "./manifest.mjs";
import {
  createProductScenarioSnapshot,
  getProductDriverIdentity,
  getProductResultEvidence,
  prepareProductScenarioSnapshot,
  PRODUCT_MODE_DESCRIPTORS,
  runPreparedProductScenario,
  verifyProductDriverIdentity,
} from "./product.mjs";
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
const PRODUCT_MODES = new Set(Object.keys(PRODUCT_MODE_DESCRIPTORS));
const PRODUCT_ENDPOINTS = new Set(["legacy-node", "rust-standalone", "rust-node"]);
const PLATFORM = process.platform === "darwin"
  ? "macos"
  : process.platform === "win32"
    ? "windows"
    : "linux";
const SHA256_PATTERN = /^[0-9a-f]{64}$/u;
const GIT_COMMIT_PATTERN = /^[0-9a-f]{40}$/u;
const PORTABLE_TOKEN = /^[A-Za-z0-9][A-Za-z0-9._-]*$/u;
const EXPORT_NAME = /^[A-Za-z_$][A-Za-z0-9_$]*$/u;
const noFollow = constants.O_NOFOLLOW ?? 0;
const directoryOnly = constants.O_DIRECTORY ?? 0;
const scenarioRuntime = new WeakMap();
const COMMON_OPTION_KEYS = Object.freeze([
  "runId",
  "runDirectory",
  "sandboxRoot",
  "cases",
  "drivers",
  "requiredCells",
  "artifacts",
  "manifestPath",
  "manifestSha256",
  "fixtureHashes",
  "driverHashes",
]);
const WRAPPER_PATHS = Object.freeze({
  "legacy-node": "conformance/legacy-pi-core/drivers/legacy.mjs",
  "rust-standalone": "conformance/legacy-pi-core/drivers/rust-standalone.mjs",
  "rust-node": "conformance/legacy-pi-core/drivers/rust-node.mjs",
});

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
  if (value !== null && typeof value === "object" && !ArrayBuffer.isView(value) && !Object.isFrozen(value)) {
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
  if (!["linux", "macos", "windows"].includes(cell.platform)) {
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
  return Object.freeze(cells);
}

function validateRepositoryName(value, label) {
  if (
    typeof value !== "string" ||
    value.length === 0 ||
    value.includes("\\") ||
    value.startsWith("/") ||
    posix.normalize(value) !== value ||
    value.split("/").some((part) => part === "" || part === "." || part === "..")
  ) {
    fail("ERR_RUN_INPUT", `${label} must be a canonical repository-relative path`);
  }
  return value;
}

function validatePortablePathSegment(segment) {
  if (
    /[\u0000-\u001f\u007f<>:"|?*]/u.test(segment) ||
    /[. ]$/u.test(segment)
  ) {
    fail("ERR_RUN_REGRESSION", "Regression references must use Windows-portable path segments");
  }
  const deviceBase = segment.split(".", 1)[0].toUpperCase();
  if (
    /^(?:CON|PRN|AUX|NUL|CONIN\$|CONOUT\$|CLOCK\$|COM[1-9¹²³]|LPT[1-9¹²³])$/u.test(
      deviceBase,
    )
  ) {
    fail("ERR_RUN_REGRESSION", "Regression references cannot use Windows device aliases");
  }
}

function validateRegressionReference(value, label) {
  if (typeof value !== "string" || value.length === 0 || /[\u0000-\u001f\u007f]/u.test(value)) {
    fail("ERR_RUN_REGRESSION", `${label} must be a non-empty repository reference`);
  }
  const parts = value.split("#");
  if (parts.length > 2) fail("ERR_RUN_REGRESSION", `${label} must contain at most one safe fragment`);
  const path = parts[0];
  if (
    path.includes("\\") ||
    /^[A-Za-z]:/u.test(path) ||
    posix.isAbsolute(path) ||
    win32.isAbsolute(path) ||
    posix.normalize(path) !== path
  ) {
    fail("ERR_RUN_REGRESSION", `${label} must use canonical repository-relative POSIX syntax`);
  }
  const segments = path.split("/");
  if (segments.some((segment) => segment.length === 0 || segment === "." || segment === "..")) {
    fail("ERR_RUN_REGRESSION", `${label} must stay within the repository`);
  }
  for (const segment of segments) validatePortablePathSegment(segment);
  if (
    parts.length === 2 &&
    parts[1].split("/").some((segment) => !/^[A-Za-z0-9][A-Za-z0-9._~-]*$/u.test(segment))
  ) {
    fail("ERR_RUN_REGRESSION", `${label} contains an unsafe fragment`);
  }
  return value;
}

function validateExportName(value, label, optional = false) {
  if (optional && value === undefined) return undefined;
  if (typeof value !== "string" || !EXPORT_NAME.test(value)) {
    fail("ERR_RUN_INPUT", `${label} must be a declared JavaScript export name`);
  }
  return value;
}

function copyProductInput(value, cell) {
  const input = {
    cell,
    mode: value.mode,
    arguments: Array.isArray(value.arguments) ? Object.freeze([...value.arguments]) : value.arguments,
    environment: isPlainObject(value.environment)
      ? Object.freeze(Object.assign(Object.create(null), value.environment))
      : value.environment,
    stdin: value.stdin instanceof Uint8Array ? Buffer.from(value.stdin) : value.stdin,
    rpcSteps: value.rpcSteps,
    timeoutMs: value.timeoutMs,
    maxOutputBytes: value.maxOutputBytes,
    signal: value.signal,
  };
  try {
    createProductScenarioSnapshot(input, Object.create(null));
  } catch (error) {
    fail("ERR_RUN_INPUT", "Scenario has invalid product execution fields", error);
  }
  return Object.freeze(input);
}

function validateNamedHashes(value, label) {
  if (!Array.isArray(value) || value.length === 0) {
    fail("ERR_RUN_INPUT", `${label} must be a non-empty array`);
  }
  const seen = new Set();
  const hashes = value.map((entry, index) => {
    validateExactProperties(entry, ["name", "sha256"], `${label}[${index}]`);
    const name = validateRepositoryName(entry.name, `${label}[${index}].name`);
    if (!SHA256_PATTERN.test(entry.sha256)) {
      fail("ERR_RUN_INPUT", `${label}[${index}].sha256 is invalid`);
    }
    if (seen.has(name)) fail("ERR_RUN_INPUT", `${label} contains duplicate name ${name}`);
    seen.add(name);
    return Object.freeze({ name, sha256: entry.sha256 });
  });
  return Object.freeze(hashes.sort((left, right) => codeUnitCompare(left.name, right.name)));
}

function validateArtifact(value, label) {
  validateExactProperties(value, ["path", "sha256"], label);
  if (typeof value.path !== "string" || !isAbsolute(value.path)) {
    fail("ERR_RUN_ARTIFACTS", `${label}.path must be absolute`);
  }
  if (!SHA256_PATTERN.test(value.sha256)) {
    fail("ERR_RUN_ARTIFACTS", `${label}.sha256 is invalid`);
  }
  return Object.freeze({ path: resolve(value.path), sha256: value.sha256 });
}

function snapshotArtifacts(value) {
  validateExactProperties(
    value,
    ["repositoryRoot", "legacyDir", "rustCli", "nodeCli", "nativeBinding", "rust", "legacy"],
    "artifacts",
  );
  if (!isAbsolute(value.repositoryRoot) || !isAbsolute(value.legacyDir)) {
    fail("ERR_RUN_ARTIFACTS", "ArtifactSet roots must be absolute");
  }
  validateExactProperties(value.rust, ["commit", "dirty"], "artifacts.rust");
  validateExactProperties(
    value.legacy,
    ["commit", "dirty", "expectedCommit", "matchesExpectedCommit"],
    "artifacts.legacy",
  );
  if (!GIT_COMMIT_PATTERN.test(value.rust.commit) || typeof value.rust.dirty !== "boolean") {
    fail("ERR_RUN_ARTIFACTS", "ArtifactSet Rust source identity is invalid");
  }
  if (
    !GIT_COMMIT_PATTERN.test(value.legacy.commit) ||
    !GIT_COMMIT_PATTERN.test(value.legacy.expectedCommit) ||
    typeof value.legacy.dirty !== "boolean" ||
    typeof value.legacy.matchesExpectedCommit !== "boolean"
  ) {
    fail("ERR_RUN_ARTIFACTS", "ArtifactSet Legacy source identity is invalid");
  }
  return deepFreeze({
    repositoryRoot: resolve(value.repositoryRoot),
    legacyDir: resolve(value.legacyDir),
    rustCli: validateArtifact(value.rustCli, "artifacts.rustCli"),
    nodeCli: validateArtifact(value.nodeCli, "artifacts.nodeCli"),
    nativeBinding: validateArtifact(value.nativeBinding, "artifacts.nativeBinding"),
    rust: { commit: value.rust.commit, dirty: value.rust.dirty },
    legacy: {
      commit: value.legacy.commit,
      dirty: value.legacy.dirty,
      expectedCommit: value.legacy.expectedCommit,
      matchesExpectedCommit: value.legacy.matchesExpectedCommit,
    },
  });
}

function validateScenario(value, label) {
  if (!isPlainObject(value)) fail("ERR_RUN_INPUT", `${label} must be an object`);
  const allowed = new Set([
    "cell",
    "mode",
    "arguments",
    "environment",
    "stdin",
    "rpcSteps",
    "timeoutMs",
    "maxOutputBytes",
    "signal",
    "prepareExport",
    "normalizers",
    "normalizerContext",
    "comparisonContract",
    "regressionReference",
    "divergenceReference",
    "projectorExport",
    "projectorReference",
  ]);
  const extra = Object.keys(value).find((key) => !allowed.has(key));
  if (extra !== undefined) fail("ERR_RUN_INPUT", `${label} has unknown property ${extra}`);
  const cell = validateCell(value.cell, `${label}.cell`);
  if (!PRODUCT_MODES.has(value.mode)) {
    fail("ERR_RUN_MODE", `${label}.mode requires print, json, or rpc transport`);
  }
  if (!Array.isArray(value.normalizers) || value.normalizers.some((name) => typeof name !== "string")) {
    fail("ERR_RUN_INPUT", `${label}.normalizers must be a string array`);
  }
  const normalizers = Object.freeze([...value.normalizers]);
  const normalizerContext = deepFreeze(copyJson(value.normalizerContext ?? {}, `${label}.normalizerContext`));
  const comparisonContract = deepFreeze(copyJson(value.comparisonContract ?? {}, `${label}.comparisonContract`));
  try {
    applyDeclaredNormalizers([], normalizers, normalizerContext);
  } catch (error) {
    const detail = error instanceof Error ? error.message : "invalid normalizer declaration";
    fail("ERR_RUN_NORMALIZER", `Scenario normalizer declaration is invalid: ${detail}`, error);
  }
  const projectorExport = validateExportName(value.projectorExport, `${label}.projectorExport`);
  const prepareExport = validateExportName(value.prepareExport, `${label}.prepareExport`, true);
  const projectorReference = validateRepositoryName(value.projectorReference, `${label}.projectorReference`);
  const regressionReference = value.regressionReference === undefined
    ? undefined
    : validateRegressionReference(value.regressionReference, `${label}.regressionReference`);
  const divergenceReference = value.divergenceReference === undefined
    ? undefined
    : validateRegressionReference(value.divergenceReference, `${label}.divergenceReference`);
  const productInput = copyProductInput(value, cell);
  return Object.freeze({
    cell,
    mode: value.mode,
    normalizers,
    normalizerContext,
    comparisonContract,
    regressionReference,
    divergenceReference,
    projectorExport,
    prepareExport,
    projectorReference,
    productInput,
  });
}

function validateCases(value) {
  if (!Array.isArray(value) || value.length === 0) fail("ERR_RUN_COVERAGE", "cases must be a non-empty array");
  const cohortKeys = new Set();
  const cellKeys = new Set();
  const cases = value.map((entry, caseIndex) => {
    validateExactProperties(entry, ["scenarios"], `cases[${caseIndex}]`);
    if (!Array.isArray(entry.scenarios) || entry.scenarios.length === 0) {
      fail("ERR_RUN_COVERAGE", `cases[${caseIndex}].scenarios must be a non-empty array`);
    }
    const scenarios = entry.scenarios.map((scenario, scenarioIndex) =>
      validateScenario(scenario, `cases[${caseIndex}].scenarios[${scenarioIndex}]`));
    const first = scenarios[0];
    const key = cohortKey(first.cell);
    if (cohortKeys.has(key)) fail("ERR_RUN_COVERAGE", `Cases contain duplicate cohort ${key}`);
    cohortKeys.add(key);
    if (scenarios.some(({ cell }) => cohortKey(cell) !== key)) {
      fail("ERR_RUN_COVERAGE", "Every case must describe one exact scenario, variant, and platform");
    }
    const endpoints = new Set();
    for (const scenario of scenarios) {
      if (endpoints.has(scenario.cell.endpoint)) {
        fail("ERR_RUN_COVERAGE", `Case contains duplicate endpoint ${scenario.cell.endpoint}`);
      }
      endpoints.add(scenario.cell.endpoint);
      const scenarioCellKey = cellKey(scenario.cell);
      if (cellKeys.has(scenarioCellKey)) fail("ERR_RUN_COVERAGE", `Cases contain duplicate cell ${scenarioCellKey}`);
      cellKeys.add(scenarioCellKey);
    }
    for (const scenario of scenarios.slice(1)) {
      if (
        scenario.mode !== first.mode ||
        !sameJson(scenario.normalizers, first.normalizers) ||
        !sameJson(scenario.normalizerContext, first.normalizerContext) ||
        !sameJson(scenario.comparisonContract, first.comparisonContract) ||
        scenario.projectorReference !== first.projectorReference ||
        scenario.projectorExport !== first.projectorExport ||
        scenario.prepareExport !== first.prepareExport
      ) {
        fail("ERR_RUN_COVERAGE", "Every endpoint in a cohort must share its semantic execution contract");
      }
    }
    return Object.freeze({ scenarios: Object.freeze(scenarios) });
  });
  return Object.freeze(cases);
}

function validateFreshPath(value, label) {
  if (typeof value !== "string" || !isAbsolute(value)) {
    fail("ERR_RUN_PATH", `${label} must be an explicit absolute path`);
  }
  return resolve(value);
}

function normalizeOptions(mode, options) {
  if (!MODE_NAMES.has(mode)) fail("ERR_RUN_MODE", "Unknown run mode");
  const allowed = mode === "baseline" ? [...COMMON_OPTION_KEYS, "oracle"] : COMMON_OPTION_KEYS;
  validateExactProperties(options, allowed, `${mode} options`);
  if (typeof options.runId !== "string" || !PORTABLE_TOKEN.test(options.runId)) {
    fail("ERR_RUN_INPUT", "runId must be a portable non-empty token");
  }
  if (typeof options.manifestPath !== "string" || !isAbsolute(options.manifestPath)) {
    fail("ERR_RUN_INPUT", "manifestPath must be an explicit absolute path");
  }
  if (!SHA256_PATTERN.test(options.manifestSha256)) fail("ERR_RUN_INPUT", "manifestSha256 is invalid");
  if (!isPlainObject(options.drivers)) fail("ERR_RUN_DRIVER", "drivers must be an endpoint-keyed object");
  const drivers = Object.freeze(Object.fromEntries(Object.keys(options.drivers).map((key) => [key, options.drivers[key]])));
  const oracle = mode === "baseline" && isPlainObject(options.oracle)
    ? Object.freeze({ ...options.oracle })
    : options.oracle;
  return {
    mode,
    runId: options.runId,
    finalRunDirectory: validateFreshPath(options.runDirectory, "runDirectory"),
    sandboxRoot: validateFreshPath(options.sandboxRoot, "sandboxRoot"),
    cases: validateCases(options.cases),
    drivers,
    callerRequiredCells: validateRequiredCells(options.requiredCells),
    artifacts: snapshotArtifacts(options.artifacts),
    manifestPath: resolve(options.manifestPath),
    manifestSha256: options.manifestSha256,
    fixtureHashes: validateNamedHashes(options.fixtureHashes, "fixtureHashes"),
    driverHashes: validateNamedHashes(options.driverHashes, "driverHashes"),
    oracle,
  };
}

function isContained(root, candidate) {
  const child = relative(root, candidate);
  return child === "" || (!isAbsolute(child) && child !== ".." && !child.startsWith(`..${sep}`));
}

function sameFileIdentity(left, right) {
  return (
    left.dev === right.dev &&
    left.ino === right.ino &&
    left.size === right.size &&
    left.mode === right.mode &&
    left.mtimeNs === right.mtimeNs &&
    left.ctimeNs === right.ctimeNs
  );
}

function publicFileIdentity(status) {
  return Object.freeze({
    dev: status.dev.toString(),
    ino: status.ino.toString(),
    size: status.size.toString(),
    mode: status.mode.toString(),
    mtimeNs: status.mtimeNs.toString(),
    ctimeNs: status.ctimeNs.toString(),
  });
}

async function stableFile(path, root, label) {
  const candidate = resolve(path);
  let canonical;
  try {
    canonical = await realpath(candidate);
  } catch (error) {
    fail("ERR_RUN_PROVENANCE", `${label} is unavailable`, error);
  }
  if (canonical !== candidate || !isContained(root, canonical)) {
    fail("ERR_RUN_PROVENANCE", `${label} must be canonical and stay within the repository root`);
  }
  const handle = await open(canonical, constants.O_RDONLY | noFollow).catch((error) =>
    fail("ERR_RUN_PROVENANCE", `${label} could not be opened safely`, error));
  let contents;
  let identity;
  try {
    const before = await handle.stat({ bigint: true });
    if (!before.isFile()) fail("ERR_RUN_PROVENANCE", `${label} must be a regular file`);
    contents = await handle.readFile();
    const after = await handle.stat({ bigint: true });
    if (!sameFileIdentity(before, after)) fail("ERR_RUN_PROVENANCE", `${label} changed while being read`);
    identity = after;
  } finally {
    await handle.close();
  }
  const current = await lstat(canonical, { bigint: true }).catch((error) =>
    fail("ERR_RUN_PROVENANCE", `${label} changed after being read`, error));
  if (current.isSymbolicLink() || !current.isFile() || !sameFileIdentity(identity, current)) {
    fail("ERR_RUN_PROVENANCE", `${label} changed after being read`);
  }
  return Object.freeze({
    path: canonical,
    contents,
    sha256: createHash("sha256").update(contents).digest("hex"),
    identity: publicFileIdentity(current),
  });
}

async function stableRepositoryFile(repositoryRoot, name, label = name) {
  validateRepositoryName(name, label);
  const path = resolve(repositoryRoot, ...name.split("/"));
  return stableFile(path, repositoryRoot, label);
}

function sameStableFile(left, right) {
  return (
    left.path === right.path &&
    left.sha256 === right.sha256 &&
    sameJson(left.identity, right.identity)
  );
}

function scenarioModuleUrl(file, reference) {
  const fragment = new URLSearchParams({
    reference,
    sha256: file.sha256,
    dev: file.identity.dev,
    ino: file.identity.ino,
  });
  return `data:text/javascript;base64,${file.contents.toString("base64")}#${fragment}`;
}

async function refreshVerifiedScenarioModule(repositoryRoot, record) {
  const current = await stableRepositoryFile(
    repositoryRoot,
    record.reference,
    `Scenario module ${record.reference}`,
  );
  if (!sameStableFile(record.file, current)) {
    fail("ERR_RUN_PROVENANCE", "Scenario module identity changed during the run");
  }
  return current;
}

async function loadVerifiedScenarioModule(repositoryRoot, reference, expectedSha256) {
  const file = await stableRepositoryFile(repositoryRoot, reference, `Scenario module ${reference}`);
  if (expectedSha256 !== undefined && file.sha256 !== expectedSha256) {
    fail("ERR_RUN_PROVENANCE", "Scenario module does not match its asserted driver hash");
  }
  let namespace;
  try {
    namespace = await import(scenarioModuleUrl(file, reference));
  } catch (error) {
    fail("ERR_RUN_PROVENANCE", "Scenario module could not be imported from its verified bytes", error);
  }
  const record = Object.freeze({ reference, file, namespace });
  await refreshVerifiedScenarioModule(repositoryRoot, record);
  return record;
}

async function loadVerifiedFixtureModules(options) {
  const expectedHashes = new Map(options.fixtureHashes.map(({ name, sha256 }) => [name, sha256]));
  const modules = new Map();
  for (const case_ of options.cases) {
    for (const name of case_.definition.fixtures) {
      if (modules.has(name)) continue;
      const reference = `conformance/legacy-pi-core/fixtures/${name}.mjs`;
      modules.set(name, await loadVerifiedScenarioModule(
        options.artifacts.repositoryRoot,
        reference,
        expectedHashes.get(reference),
      ));
    }
  }
  options.fixtureModules = modules;
}

function selectedModuleExport(record, name, label) {
  let value;
  try {
    if (!Object.hasOwn(record.namespace, name)) {
      fail("ERR_RUN_PROVENANCE", `${label} is not declared by the verified scenario module`);
    }
    value = record.namespace[name];
  } catch (error) {
    if (error instanceof RunModeError) throw error;
    fail("ERR_RUN_PROVENANCE", `${label} could not be resolved from the verified scenario module`, error);
  }
  if (typeof value !== "function") {
    fail("ERR_RUN_PROVENANCE", `${label} must be a function exported by the verified scenario module`);
  }
  return value;
}

async function resolveScenarioCallbacks(options) {
  const expectedHashes = new Map(options.driverHashes.map(({ name, sha256 }) => [name, sha256]));
  const modules = new Map();
  for (const case_ of options.cases) {
    const reference = case_.scenarios[0].projectorReference;
    if (!modules.has(reference)) {
      modules.set(reference, await loadVerifiedScenarioModule(
        options.artifacts.repositoryRoot,
        reference,
        expectedHashes.get(reference),
      ));
    }
  }
  for (const case_ of options.cases) {
    for (const scenario of case_.scenarios) {
      const module = modules.get(scenario.projectorReference);
      const projector = selectedModuleExport(module, scenario.projectorExport, "Scenario projector export");
      const prepare = scenario.prepareExport === undefined
        ? undefined
        : selectedModuleExport(module, scenario.prepareExport, "Scenario prepare export");
      const productSnapshot = createProductScenarioSnapshot({
        ...scenario.productInput,
        ...(prepare === undefined ? {} : { prepare }),
      }, Object.create(null));
      scenarioRuntime.set(scenario, Object.freeze({
        projector,
        productSnapshot,
        module: Object.freeze({
          reference: module.reference,
          sha256: module.file.sha256,
          identity: module.file.identity,
          projectorExport: scenario.projectorExport,
          prepareExport: scenario.prepareExport,
        }),
      }));
    }
  }
  options.scenarioModules = Object.freeze([...modules.values()]);
}

async function refreshScenarioModules(options) {
  for (const record of options.scenarioModules ?? []) {
    await refreshVerifiedScenarioModule(options.artifacts.repositoryRoot, record);
  }
}

async function readStableManifest(options) {
  const file = await stableFile(options.manifestPath, options.artifacts.repositoryRoot, "Manifest");
  if (file.sha256 !== options.manifestSha256) {
    fail("ERR_RUN_MANIFEST", "Manifest does not match its asserted SHA-256 digest");
  }
  let value;
  try {
    value = JSON.parse(file.contents.toString("utf8"));
    validateManifest(value);
  } catch (error) {
    fail("ERR_RUN_MANIFEST", "Manifest is not a valid legacy Pi core manifest", error);
  }
  return deepFreeze(value);
}

function selectModeCells(mode, cells) {
  const dual = cells.filter(
    (cell) => cell.acceptanceKind === "dual" && cell.endpoint !== "rust-acp",
  );
  if (mode === "baseline") return dual.filter(({ endpoint }) => endpoint !== "legacy-node");
  if (mode === "capture") return dual.filter(({ endpoint }) => endpoint === "legacy-node");
  return cells.filter(({ endpoint }) => endpoint !== "rust-acp");
}

function sameCell(left, right) {
  return cellKey(left) === cellKey(right) && left.acceptanceKind === right.acceptanceKind;
}

function deriveManifestCoverage(options) {
  const manifestCells = expandRequiredCells(options.manifest);
  const definitions = new Map(options.manifest.scenarios.map((definition) => [definition.id, definition]));
  const cases = [];
  const requiredCells = [];
  for (const case_ of options.cases) {
    const first = case_.scenarios[0];
    const definition = definitions.get(first.cell.scenarioId);
    if (definition === undefined) fail("ERR_RUN_COVERAGE", "A selected scenario is not declared by the manifest");
    const expectedProjector = `conformance/legacy-pi-core/scenarios/${definition.id}.mjs`;
    if (case_.scenarios.some(({ projectorReference }) => projectorReference !== expectedProjector)) {
      fail("ERR_RUN_PROVENANCE", "Scenario projector reference does not match its declared module");
    }
    if (case_.scenarios.some(({ normalizers }) => !sameJson(normalizers, definition.normalizers))) {
      fail("ERR_RUN_NORMALIZER", "Scenario normalizers do not exactly match the manifest declaration");
    }
    const cohortCells = manifestCells.filter((cell) => cohortKey(cell) === cohortKey(first.cell));
    const expectedCells = selectModeCells(options.mode, cohortCells);
    if (expectedCells.length === 0) {
      fail("ERR_RUN_COVERAGE", `Manifest cohort ${cohortKey(first.cell)} has no applicable ${options.mode} cells`);
    }
    if (expectedCells.some(({ platform }) => platform !== PLATFORM)) {
      fail("ERR_RUN_PLATFORM", "Selected cells are not applicable to the current host platform");
    }
    const byEndpoint = new Map(case_.scenarios.map((scenario) => [scenario.cell.endpoint, scenario]));
    if (byEndpoint.size !== expectedCells.length || case_.scenarios.length !== expectedCells.length) {
      fail("ERR_RUN_COVERAGE", `Case ${cohortKey(first.cell)} does not exactly cover its manifest endpoints`);
    }
    const ordered = expectedCells.map((cell) => {
      const scenario = byEndpoint.get(cell.endpoint);
      if (scenario === undefined || !sameCell(scenario.cell, cell)) {
        fail("ERR_RUN_COVERAGE", `Case ${cohortKey(first.cell)} does not exactly match the manifest shard`);
      }
      if (
        options.mode === "baseline" &&
        (typeof scenario.regressionReference !== "string" || scenario.regressionReference.length === 0)
      ) {
        fail("ERR_RUN_INPUT", "Baseline Rust scenarios require an owning regression reference");
      }
      return scenario;
    });
    cases.push(Object.freeze({ scenarios: Object.freeze(ordered), definition }));
    requiredCells.push(...expectedCells.map((cell) => Object.freeze({ ...cell })));
  }
  if (options.callerRequiredCells.length !== requiredCells.length) {
    fail("ERR_RUN_COVERAGE", "requiredCells does not exactly match the manifest-derived shard");
  }
  const assertedByKey = new Map(options.callerRequiredCells.map((cell) => [cellKey(cell), cell]));
  for (const cell of requiredCells) {
    const asserted = assertedByKey.get(cellKey(cell));
    if (asserted === undefined || asserted.acceptanceKind !== cell.acceptanceKind) {
      fail("ERR_RUN_COVERAGE", "requiredCells does not exactly match the manifest-derived shard");
    }
  }
  options.cases = Object.freeze(cases);
  options.requiredCells = Object.freeze(requiredCells);
}

function expectedProvenanceNames(options) {
  const fixtureNames = new Set();
  const driverNames = new Set([
    "conformance/legacy-pi-core/drivers/run.mjs",
    "conformance/legacy-pi-core/drivers/product.mjs",
  ]);
  const manifestCells = expandRequiredCells(options.manifest);
  for (const case_ of options.cases) {
    for (const fixture of case_.definition.fixtures) {
      if (!PORTABLE_TOKEN.test(fixture)) fail("ERR_RUN_PROVENANCE", "Manifest fixture name is not portable");
      fixtureNames.add(`conformance/legacy-pi-core/fixtures/${fixture}.mjs`);
    }
    if (!PORTABLE_TOKEN.test(case_.definition.driver)) {
      fail("ERR_RUN_PROVENANCE", "Manifest driver name is not portable");
    }
    driverNames.add(`conformance/legacy-pi-core/drivers/${case_.definition.driver}.mjs`);
    for (const scenario of case_.scenarios) driverNames.add(scenario.projectorReference);
    const cohortEndpoints = manifestCells
      .filter(
        (cell) =>
          cohortKey(cell) === cohortKey(case_.scenarios[0].cell) &&
          cell.endpoint !== "rust-acp",
      )
      .map(({ endpoint }) => endpoint);
    for (const endpoint of cohortEndpoints) driverNames.add(WRAPPER_PATHS[endpoint]);
  }
  return {
    fixtures: [...fixtureNames].sort(codeUnitCompare),
    drivers: [...driverNames].sort(codeUnitCompare),
  };
}

async function verifyNamedHashAssertion(repositoryRoot, asserted, expectedNames, label) {
  if (!sameJson(asserted.map(({ name }) => name), expectedNames)) {
    fail("ERR_RUN_PROVENANCE", `${label} does not name the closed manifest-derived provenance set`);
  }
  const verified = [];
  for (const entry of asserted) {
    const current = await stableRepositoryFile(repositoryRoot, entry.name, `${label} ${entry.name}`);
    if (current.sha256 !== entry.sha256) {
      fail("ERR_RUN_PROVENANCE", `${label} source ${entry.name} does not match its asserted digest`);
    }
    verified.push(Object.freeze({ name: entry.name, sha256: current.sha256 }));
  }
  return Object.freeze(verified);
}

async function verifyProvenance(options) {
  const expected = options.provenanceNames ?? expectedProvenanceNames(options);
  options.provenanceNames = expected;
  const [fixtureHashes, driverHashes] = await Promise.all([
    verifyNamedHashAssertion(
      options.artifacts.repositoryRoot,
      options.fixtureHashes,
      expected.fixtures,
      "fixtureHashes",
    ),
    verifyNamedHashAssertion(
      options.artifacts.repositoryRoot,
      options.driverHashes,
      expected.drivers,
      "driverHashes",
    ),
  ]);
  if (!sameJson(fixtureHashes, options.fixtureHashes) || !sameJson(driverHashes, options.driverHashes)) {
    fail("ERR_RUN_PROVENANCE", "Harness provenance changed during verification");
  }
}

function validateSourcePolicy(artifacts, mode) {
  if (mode === "capture" || mode === "formal") {
    if (
      artifacts.legacy.commit !== LEGACY_ORACLE_COMMIT ||
      artifacts.legacy.expectedCommit !== LEGACY_ORACLE_COMMIT ||
      artifacts.legacy.matchesExpectedCommit !== true ||
      artifacts.legacy.dirty !== false
    ) {
      fail("ERR_RUN_PROVENANCE", "Live oracle execution requires the exact clean pinned Legacy source");
    }
  }
  if (mode === "formal" && artifacts.rust.dirty !== false) {
    fail("ERR_RUN_PROVENANCE", "Formal execution requires clean Rust source provenance");
  }
}

async function refreshArtifacts(options) {
  let current;
  try {
    current = await resolveArtifacts({
      repositoryRoot: options.artifacts.repositoryRoot,
      legacyDir: options.artifacts.legacyDir,
      rustCli: options.artifacts.rustCli.path,
      nodeCli: options.artifacts.nodeCli.path,
      nativeBinding: options.artifacts.nativeBinding.path,
      formal: options.mode === "formal",
    });
  } catch (error) {
    fail("ERR_RUN_PROVENANCE", "ArtifactSet could not be freshly resolved", error);
  }
  const snapshot = snapshotArtifacts(current);
  validateSourcePolicy(snapshot, options.mode);
  if (!sameJson(snapshot, options.artifacts)) {
    fail("ERR_RUN_PROVENANCE", "Fresh source or artifact identity does not match the run snapshot");
  }
}

function copyDriverIdentity(identity) {
  return deepFreeze(JSON.parse(JSON.stringify(identity)));
}

function validateDriverAgainstArtifacts(identity, artifacts) {
  if (identity.endpoint === "rust-standalone") {
    if (
      identity.sourceRoot !== artifacts.repositoryRoot ||
      identity.artifact?.path !== artifacts.rustCli.path ||
      identity.artifact?.sha256 !== artifacts.rustCli.sha256
    ) {
      fail("ERR_RUN_DRIVER", "Standalone driver does not match the verified ArtifactSet");
    }
    return;
  }
  if (identity.endpoint === "rust-node") {
    if (
      identity.sourceRoot !== artifacts.repositoryRoot ||
      identity.script?.path !== artifacts.nodeCli.path ||
      identity.script?.sha256 !== artifacts.nodeCli.sha256 ||
      identity.binding?.path !== artifacts.nativeBinding.path ||
      identity.binding?.sha256 !== artifacts.nativeBinding.sha256
    ) {
      fail("ERR_RUN_DRIVER", "Node-hosted Rust driver does not match the verified ArtifactSet");
    }
    return;
  }
  const expectedScript = resolve(
    artifacts.legacyDir,
    "packages",
    "coding-agent",
    "dist",
    "bundle",
    "cli.js",
  );
  if (identity.sourceRoot !== artifacts.legacyDir || identity.script?.path !== expectedScript) {
    fail("ERR_RUN_DRIVER", "Legacy driver does not match the verified pinned source checkout");
  }
}

function validateDrivers(options) {
  const selectedEndpoints = [...new Set(options.requiredCells.map(({ endpoint }) => endpoint))].sort(codeUnitCompare);
  const actualEndpoints = Object.keys(options.drivers).sort(codeUnitCompare);
  if (!sameJson(actualEndpoints, selectedEndpoints)) {
    fail("ERR_RUN_DRIVER", "drivers must contain exactly the manifest-selected endpoint identities");
  }
  const identities = Object.create(null);
  for (const endpoint of selectedEndpoints) {
    const driver = options.drivers[endpoint];
    if (driver === undefined || driver.endpoint !== endpoint) {
      fail("ERR_RUN_DRIVER", `Missing concrete driver for ${endpoint}`);
    }
    let identity;
    try {
      identity = getProductDriverIdentity(driver);
    } catch (error) {
      fail("ERR_RUN_DRIVER", `Driver ${endpoint} was not constructed by the product harness`, error);
    }
    validateDriverAgainstArtifacts(identity, options.artifacts);
    identities[endpoint] = copyDriverIdentity(identity);
  }
  options.driverIdentities = Object.freeze(identities);
}

async function verifyDrivers(options) {
  for (const [endpoint, driver] of Object.entries(options.drivers)) {
    let identity;
    try {
      identity = await verifyProductDriverIdentity(driver);
    } catch (error) {
      fail("ERR_RUN_DRIVER", `Driver ${endpoint} failed launch-boundary verification`, error);
    }
    validateDriverAgainstArtifacts(identity, options.artifacts);
    if (!sameJson(identity, options.driverIdentities[endpoint])) {
      fail("ERR_RUN_DRIVER", `Driver ${endpoint} identity changed during the run`);
    }
  }
}

async function refreshManifest(options) {
  const current = await readStableManifest(options);
  if (!sameJson(current, options.manifest)) {
    fail("ERR_RUN_MANIFEST", "Manifest contents changed during the run");
  }
}

async function refreshRunIdentity(options) {
  await refreshManifest(options);
  await refreshArtifacts(options);
  await verifyProvenance(options);
  await verifyDrivers(options);
  await refreshScenarioModules(options);
  for (const record of options.fixtureModules?.values() ?? []) {
    await refreshVerifiedScenarioModule(options.artifacts.repositoryRoot, record);
  }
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

function sameDirectoryIdentity(left, right) {
  return (
    left.isDirectory() &&
    right.isDirectory() &&
    !left.isSymbolicLink() &&
    !right.isSymbolicLink() &&
    samePathIdentity(left, right)
  );
}

function samePathIdentity(left, right) {
  return left.dev === right.dev && left.ino === right.ino && left.mode === right.mode;
}

function sanitizedFailureCode(error) {
  const code = error instanceof RunModeError ? error.code : error?.code;
  return typeof code === "string" && /^[A-Z][A-Z0-9_]*$/u.test(code) ? code : "ERR_UNKNOWN";
}

function cleanupFailure(primaryError, failures) {
  const cleanupFailures = Object.freeze(failures.map(({ operation, error }) => Object.freeze({
    operation,
    code: sanitizedFailureCode(error),
  })));
  const primaryCode = primaryError === undefined ? undefined : sanitizedFailureCode(primaryError);
  const message = primaryCode === "ERR_RUN_PUBLICATION"
    ? "Run publication failed and cleanup failed"
    : primaryError === undefined
      ? "Run cleanup failed"
      : "Run failed and cleanup failed";
  const cause = new AggregateError(
    cleanupFailures.map(({ operation, code }) =>
      new RunModeError("ERR_RUN_CLEANUP_STEP", `${operation} failed (${code})`)),
    message,
  );
  const error = new RunModeError("ERR_RUN_CLEANUP", message, { cause });
  Object.defineProperties(error, {
    primaryCode: { value: primaryCode, enumerable: true },
    cleanupFailures: { value: cleanupFailures, enumerable: true },
  });
  return error;
}

async function collectCleanupFailure(failures, operation, callback) {
  try {
    await callback();
  } catch (error) {
    failures.push({ operation, error });
  }
}

async function createPublication(finalRunDirectory, runId) {
  const parentPath = dirname(finalRunDirectory);
  const parent = await realpath(parentPath).catch((error) =>
    fail("ERR_RUN_PATH", "Run directory parent is unavailable", error));
  if (parent !== parentPath) fail("ERR_RUN_PATH", "Run directory parent must be canonical");
  const parentIdentity = await lstat(parent, { bigint: true }).catch((error) =>
    fail("ERR_RUN_PATH", "Run directory parent is unavailable", error));
  if (parentIdentity.isSymbolicLink() || !parentIdentity.isDirectory()) {
    fail("ERR_RUN_PATH", "Run directory parent must be a non-symlink directory");
  }
  const lockPath = join(parent, `.${basename(finalRunDirectory)}.publish.lock`);
  const publication = {
    finalRunDirectory,
    parent,
    parentIdentity,
    lockPath,
    lockHandle: undefined,
    lockIdentity: undefined,
    stage: undefined,
    stageIdentity: undefined,
    renamed: false,
    published: false,
  };
  try {
    try {
      publication.lockHandle = await open(
        lockPath,
        constants.O_CREAT | constants.O_EXCL | constants.O_WRONLY | noFollow,
        0o600,
      );
    } catch (error) {
      fail("ERR_RUN_FRESHNESS", "Run publication is already reserved", error);
    }
    publication.lockIdentity = await publication.lockHandle.stat({ bigint: true });
    const lockPathIdentity = await lstat(lockPath, { bigint: true });
    if (
      !publication.lockIdentity.isFile() ||
      lockPathIdentity.isSymbolicLink() ||
      !lockPathIdentity.isFile() ||
      !samePathIdentity(lockPathIdentity, publication.lockIdentity)
    ) {
      fail("ERR_RUN_PUBLICATION", "Run publication lock identity changed during construction");
    }
    await publication.lockHandle.writeFile(`${runId}\n`, "utf8");
    await publication.lockHandle.sync();
    publication.stage = await mkdtemp(join(parent, `.${basename(finalRunDirectory)}.stage-`));
    publication.stageIdentity = await lstat(publication.stage, { bigint: true });
    if (publication.stageIdentity.isSymbolicLink() || !publication.stageIdentity.isDirectory()) {
      fail("ERR_RUN_PUBLICATION", "Staged run directory has an invalid construction identity");
    }
    return publication;
  } catch (error) {
    const failures = [];
    if (publication.stage !== undefined) {
      if (publication.stageIdentity === undefined) {
        failures.push({
          operation: "staged run directory identity cleanup",
          error: new RunModeError("ERR_RUN_CLEANUP_IDENTITY", "Staged run directory identity is unavailable"),
        });
      } else {
        await collectCleanupFailure(failures, "staged run directory cleanup", () =>
          removeOwnedPath(publication.stage, publication.stageIdentity, true));
      }
    }
    await closePublicationLock(publication, failures);
    if (failures.length > 0) throw cleanupFailure(error, failures);
    throw error;
  }
}

async function removeOwnedPath(path, identity, directory) {
  if (identity === undefined) {
    fail("ERR_RUN_CLEANUP", "Owned publication path identity is unavailable during cleanup");
  }
  let current;
  try {
    current = await lstat(path, { bigint: true });
  } catch (error) {
    if (error?.code === "ENOENT") return;
    throw error;
  }
  const expectedType = directory ? current.isDirectory() : current.isFile();
  if (current.isSymbolicLink() || !expectedType || !samePathIdentity(current, identity)) {
    fail("ERR_RUN_CLEANUP", "Owned publication path identity changed during cleanup");
  }
  if (directory) await rm(path, { recursive: true, force: true });
  else await unlink(path);
}

async function closePublicationLock(publication, failures) {
  if (publication.lockHandle !== undefined) {
    const lockHandle = publication.lockHandle;
    publication.lockHandle = undefined;
    await collectCleanupFailure(failures, "publication lock close", () => lockHandle.close());
  }
  if (publication.lockIdentity !== undefined) {
    await collectCleanupFailure(failures, "publication lock cleanup", () =>
      removeOwnedPath(publication.lockPath, publication.lockIdentity, false));
  }
}

async function abortPublication(publication, failures) {
  if (publication === undefined) return;
  if (!publication.published) {
    const ownedPath = publication.renamed ? publication.finalRunDirectory : publication.stage;
    if (ownedPath !== undefined && publication.stageIdentity !== undefined) {
      await collectCleanupFailure(failures, "staged run directory cleanup", () =>
        removeOwnedPath(ownedPath, publication.stageIdentity, true));
    }
  }
  await closePublicationLock(publication, failures);
}

async function publishRunDirectory(publication) {
  const currentParent = await lstat(publication.parent, { bigint: true }).catch((error) =>
    fail("ERR_RUN_PUBLICATION", "Run directory parent changed before publication", error));
  if (!sameDirectoryIdentity(currentParent, publication.parentIdentity)) {
    fail("ERR_RUN_PUBLICATION", "Run directory parent changed before publication");
  }
  async function assertFinalPathFresh() {
    try {
      await lstat(publication.finalRunDirectory);
      fail("ERR_RUN_FRESHNESS", "Final run directory was claimed before atomic publication");
    } catch (error) {
      if (error instanceof RunModeError) throw error;
      if (error?.code !== "ENOENT") fail("ERR_RUN_PUBLICATION", "Final run path could not be verified", error);
    }
  }

  function assertStageIdentity(identity, message) {
    if (!sameDirectoryIdentity(identity, publication.stageIdentity)) {
      fail("ERR_RUN_PUBLICATION", message);
    }
  }

  await assertFinalPathFresh();
  const stagePathIdentity = await lstat(publication.stage, { bigint: true }).catch((error) =>
    fail("ERR_RUN_PUBLICATION", "Staged run directory is unavailable", error));
  assertStageIdentity(stagePathIdentity, "Staged run directory identity changed before publication");

  let stageHandle;
  let parentHandle;
  let primaryError;
  const handleFailures = [];
  try {
    stageHandle = await open(
      publication.stage,
      constants.O_RDONLY | noFollow | directoryOnly,
    ).catch((error) => fail("ERR_RUN_PUBLICATION", "Staged run directory is unavailable", error));
    assertStageIdentity(
      await stageHandle.stat({ bigint: true }),
      "Opened staged run directory does not match its construction identity",
    );
    assertStageIdentity(
      await lstat(publication.stage, { bigint: true }),
      "Staged run directory pathname changed after opening",
    );
    await stageHandle.sync().catch((error) =>
      fail("ERR_RUN_PUBLICATION", "Staged run directory synchronization failed", error));
    assertStageIdentity(
      await lstat(publication.stage, { bigint: true }),
      "Staged run directory pathname changed before atomic publication",
    );
    const refreshedParent = await lstat(publication.parent, { bigint: true }).catch((error) =>
      fail("ERR_RUN_PUBLICATION", "Run directory parent changed before atomic publication", error));
    if (!sameDirectoryIdentity(refreshedParent, publication.parentIdentity)) {
      fail("ERR_RUN_PUBLICATION", "Run directory parent changed before atomic publication");
    }
    await assertFinalPathFresh();
    try {
      // Node exposes no portable rename-by-handle primitive, leaving this final check-to-rename interval.
      await rename(publication.stage, publication.finalRunDirectory);
      publication.renamed = true;
    } catch (error) {
      fail("ERR_RUN_PUBLICATION", "Final run directory could not be published atomically", error);
    }
    assertStageIdentity(
      await lstat(publication.finalRunDirectory, { bigint: true }),
      "Published run directory does not match the verified stage identity",
    );
    assertStageIdentity(
      await stageHandle.stat({ bigint: true }),
      "Published run directory handle changed during atomic publication",
    );
    parentHandle = await open(
      publication.parent,
      constants.O_RDONLY | noFollow | directoryOnly,
    ).catch((error) =>
      fail("ERR_RUN_PUBLICATION", "Published run parent could not be opened for synchronization", error));
    if (!sameDirectoryIdentity(await parentHandle.stat({ bigint: true }), publication.parentIdentity)) {
      fail("ERR_RUN_PUBLICATION", "Published run parent handle changed before synchronization");
    }
    await parentHandle.sync().catch((error) =>
      fail("ERR_RUN_PUBLICATION", "Published run parent synchronization failed", error));
  } catch (error) {
    primaryError = error instanceof RunModeError
      ? error
      : new RunModeError("ERR_RUN_PUBLICATION", "Run publication failed closed", { cause: error });
  }
  if (parentHandle !== undefined) {
    await collectCleanupFailure(handleFailures, "published run parent handle close", () => parentHandle.close());
  }
  if (primaryError !== undefined || handleFailures.length > 0) {
    if (stageHandle !== undefined) {
      await collectCleanupFailure(handleFailures, "staged run directory handle close", () => stageHandle.close());
    }
    if (handleFailures.length > 0) throw cleanupFailure(primaryError, handleFailures);
    throw primaryError;
  }

  const lockFailures = [];
  await closePublicationLock(publication, lockFailures);
  if (lockFailures.length > 0) {
    await collectCleanupFailure(lockFailures, "staged run directory handle close", () => stageHandle.close());
    throw cleanupFailure(undefined, lockFailures);
  }
  try {
    assertStageIdentity(
      await lstat(publication.finalRunDirectory, { bigint: true }),
      "Published run directory identity changed before publication completed",
    );
    assertStageIdentity(
      await stageHandle.stat({ bigint: true }),
      "Published run directory handle changed before publication completed",
    );
  } catch (error) {
    primaryError = error instanceof RunModeError
      ? error
      : new RunModeError("ERR_RUN_PUBLICATION", "Published run identity verification failed", { cause: error });
  }
  await collectCleanupFailure(handleFailures, "staged run directory handle close", () => stageHandle.close());
  if (handleFailures.length > 0) throw cleanupFailure(primaryError, handleFailures);
  if (primaryError !== undefined) throw primaryError;
  const finalIdentity = await lstat(publication.finalRunDirectory, { bigint: true }).catch((error) =>
    fail("ERR_RUN_PUBLICATION", "Published run directory is unavailable before completion", error));
  assertStageIdentity(finalIdentity, "Published run directory identity changed before publication completed");
  publication.published = true;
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
  const canonicalPath = resolve(canonicalRoot, ...path.split("/"));
  const file = await stableFile(canonicalPath, canonicalRoot, "Oracle capture");
  if (file.sha256 !== oracle.sha256) fail("ERR_RUN_ORACLE", "Oracle capture digest does not match review metadata");
  let value;
  try {
    value = JSON.parse(file.contents.toString("utf8"));
  } catch (error) {
    fail("ERR_RUN_ORACLE", "Oracle capture must contain valid JSON", error);
  }
  return { root: canonicalRoot, path, sha256: file.sha256, value };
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
      [
        "cell",
        "mode",
        "protocol",
        "presentation",
        "normalizers",
        "normalizerContext",
        "comparisonContract",
        "semantic",
      ],
      `oracle captures[${index}]`,
    );
    const cell = validateCell(entry.cell, `oracle captures[${index}].cell`);
    if (cell.endpoint !== "legacy-node" || cell.acceptanceKind !== "dual") {
      fail("ERR_RUN_ORACLE", "Oracle captures must identify Legacy dual cells");
    }
    const descriptor = PRODUCT_MODE_DESCRIPTORS[entry.mode];
    if (descriptor === undefined) fail("ERR_RUN_ORACLE", "Oracle capture mode is unsupported");
    if (entry.protocol !== descriptor.protocol || entry.presentation !== descriptor.presentation) {
      fail("ERR_RUN_ORACLE", "Oracle protocol and presentation do not match the canonical mode descriptor");
    }
    if (!Array.isArray(entry.normalizers) || entry.normalizers.some((name) => typeof name !== "string")) {
      fail("ERR_RUN_ORACLE", "Oracle normalizers must be a string array");
    }
    const capture = deepFreeze({
      cell,
      mode: entry.mode,
      protocol: entry.protocol,
      presentation: entry.presentation,
      normalizers: [...entry.normalizers],
      normalizerContext: copyJson(entry.normalizerContext, "oracle normalizerContext"),
      comparisonContract: copyJson(entry.comparisonContract, "oracle comparisonContract"),
      semantic: copyJson(entry.semantic, "oracle semantic"),
    });
    const key = cohortKey(cell);
    if (captures.has(key)) fail("ERR_RUN_ORACLE", `Oracle capture contains duplicate cohort ${key}`);
    captures.set(key, capture);
  }
  const selectedKeys = options.cases.map((case_) => cohortKey(case_.scenarios[0].cell)).sort(codeUnitCompare);
  const captureKeys = [...captures.keys()].sort(codeUnitCompare);
  if (!sameJson(selectedKeys, captureKeys)) {
    fail("ERR_RUN_ORACLE", "Oracle capture cohorts do not exactly match the selected manifest cohorts");
  }
  for (const case_ of options.cases) {
    const scenario = case_.scenarios[0];
    const capture = captures.get(cohortKey(scenario.cell));
    if (
      capture === undefined ||
      capture.mode !== scenario.mode ||
      !sameJson(capture.normalizers, scenario.normalizers) ||
      !sameJson(capture.normalizerContext, scenario.normalizerContext) ||
      !sameJson(capture.comparisonContract, scenario.comparisonContract)
    ) {
      fail("ERR_RUN_ORACLE", "Oracle capture semantic contract does not match the selected scenario");
    }
  }
  return captures;
}

function healthyResult(result) {
  const sequenceComplete = result.kind !== "product-sequence-result" ||
    (result.executionCount === result.plannedExecutionCount &&
      result.executions?.length === result.executionCount);
  return (
    sequenceComplete &&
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
    result.outcome.status === "spawn-error" ||
    result.stdoutTruncated ||
    result.stderrTruncated
  );
}

function evidenceReference(endpoint, kind, published) {
  return Object.freeze({ endpoint, kind, ...published });
}

function sanitizedDriverIdentity(identity, scenarioModule) {
  const artifact = (value) => value === undefined
    ? undefined
    : { sha256: value.sha256, identity: { ...value.identity } };
  return {
    kind: "driver-identity",
    endpoint: identity.endpoint,
    launch: identity.launch,
    nodeRuntime: artifact(identity.nodeRuntime),
    artifact: artifact(identity.artifact),
    script: artifact(identity.script),
    binding: artifact(identity.binding),
    scenarioModule: {
      reference: scenarioModule.reference,
      sha256: scenarioModule.sha256,
      identity: { ...scenarioModule.identity },
      projectorExport: scenarioModule.projectorExport,
      ...(scenarioModule.prepareExport === undefined
        ? {}
        : { prepareExport: scenarioModule.prepareExport }),
    },
  };
}

async function publishProcessEvidence(options, scenario, result) {
  const runtime = scenarioRuntime.get(scenario);
  if (runtime === undefined) fail("ERR_RUN_PROVENANCE", "Scenario callbacks were not verified by this harness");
  const bytes = getProductResultEvidence(result);
  const stem = evidenceStem(scenario.cell);
  const stdout = await writeRawArtifact({
    runDirectory: options.runDirectory,
    path: `raw/${stem}.stdout.bin`,
    data: bytes.stdout,
  });
  const stderr = await writeRawArtifact({
    runDirectory: options.runDirectory,
    path: `raw/${stem}.stderr.bin`,
    data: bytes.stderr,
  });
  const processResult = await writeRawArtifact({
    runDirectory: options.runDirectory,
    path: `raw/${stem}.process.json`,
    data: `${JSON.stringify(result, null, 2)}\n`,
  });
  const driverIdentity = await writeRawArtifact({
    runDirectory: options.runDirectory,
    path: `raw/${stem}.driver.json`,
    data: `${JSON.stringify(sanitizedDriverIdentity(
      options.driverIdentities[scenario.cell.endpoint],
      runtime.module,
    ), null, 2)}\n`,
  });
  const executionArtifacts = await Promise.all((bytes.executions ?? []).map(async (execution, index) => {
    const number = index + 1;
    const [executionStdout, executionStderr] = await Promise.all([
      writeRawArtifact({
        runDirectory: options.runDirectory,
        path: `raw/${stem}.execution-${number}.stdout.bin`,
        data: execution.stdout,
      }),
      writeRawArtifact({
        runDirectory: options.runDirectory,
        path: `raw/${stem}.execution-${number}.stderr.bin`,
        data: execution.stderr,
      }),
    ]);
    return [
      evidenceReference(scenario.cell.endpoint, `execution-${number}-stdout`, executionStdout),
      evidenceReference(scenario.cell.endpoint, `execution-${number}-stderr`, executionStderr),
    ];
  }));
  return {
    raw: [
      evidenceReference(scenario.cell.endpoint, "stdout", stdout),
      evidenceReference(scenario.cell.endpoint, "stderr", stderr),
      evidenceReference(scenario.cell.endpoint, "process-result", processResult),
      evidenceReference(scenario.cell.endpoint, "driver-identity", driverIdentity),
      ...executionArtifacts.flat(),
    ],
    semantic: [],
  };
}

async function publishObservationFailure(options, scenario, code) {
  const published = await writeRawArtifact({
    runDirectory: options.runDirectory,
    path: `semantic/${evidenceStem(scenario.cell)}.observation-failure.json`,
    data: `${JSON.stringify({ kind: "observation-failure", code }, null, 2)}\n`,
  });
  return evidenceReference(scenario.cell.endpoint, "observation-failure", published);
}

async function publishNormalized(options, scenario, normalized) {
  const published = await writeRawArtifact({
    runDirectory: options.runDirectory,
    path: `semantic/${evidenceStem(scenario.cell)}.normalized.json`,
    data: `${JSON.stringify(normalized, null, 2)}\n`,
  });
  return evidenceReference(scenario.cell.endpoint, "normalized", published);
}

async function publishComparison(options, scenario, comparison) {
  const published = await writeRawArtifact({
    runDirectory: options.runDirectory,
    path: `semantic/${evidenceStem(scenario.cell)}.comparison.json`,
    data: `${JSON.stringify(comparison, null, 2)}\n`,
  });
  return evidenceReference(scenario.cell.endpoint, "comparison", published);
}

async function executeScenario(options, prepared) {
  const { scenario, sandbox, registry, productSnapshot } = prepared;
  try {
    await refreshScenarioModules(options);
    const runtime = scenarioRuntime.get(scenario);
    if (runtime === undefined) fail("ERR_RUN_PROVENANCE", "Scenario callbacks were not verified by this harness");
    const result = await runPreparedProductScenario(
      options.drivers[scenario.cell.endpoint],
      productSnapshot,
      sandbox,
      registry,
    );
    const evidence = await publishProcessEvidence(options, scenario, result);
    let normalized;
    let observationFailure;
    if (healthyResult(result)) {
      let projected;
      try {
        projected = await runtime.projector(result);
      } catch {
        observationFailure = "projector-failed";
      }
      if (observationFailure === undefined) {
        try {
          normalized = applyDeclaredNormalizers(
            projected,
            scenario.normalizers,
            scenario.normalizerContext,
          );
        } catch {
          observationFailure = "normalizer-failed";
        }
      }
      if (observationFailure === undefined) {
        evidence.semantic.push(await publishNormalized(options, scenario, normalized));
      } else {
        evidence.semantic.push(await publishObservationFailure(options, scenario, observationFailure));
      }
    }
    return { scenario, result, normalized, observationFailure, evidence };
  } finally {
    try {
      await registry.closeAll("scenario execution complete");
    } finally {
      await sandbox.dispose();
    }
  }
}

async function prepareScenarios(options) {
  const preparedCases = [];
  const preparedItems = [];
  try {
    for (const case_ of options.cases) {
      const items = [];
      const fixtures = Object.freeze(Object.fromEntries(
        case_.definition.fixtures.map((name) => [name, options.fixtureModules.get(name).namespace]),
      ));
      for (const scenario of case_.scenarios) {
        const runtime = scenarioRuntime.get(scenario);
        if (runtime === undefined) fail("ERR_RUN_PROVENANCE", "Scenario callbacks were not verified by this harness");
        const registry = new ProcessRegistry();
        const sandbox = await createScenarioSandbox({
          root: options.sandboxRoot,
          cellKey: cellKey(scenario.cell),
        });
        const item = { scenario, registry, sandbox };
        preparedItems.push(item);
        item.productSnapshot = await prepareProductScenarioSnapshot(
          runtime.productSnapshot,
          sandbox,
          registry,
          { fixtures },
        );
        items.push(item);
      }
      preparedCases.push(Object.freeze({ definition: case_.definition, scenarios: Object.freeze(items) }));
    }
    options.preparedItems = preparedItems;
    options.preparedCases = Object.freeze(preparedCases);
  } catch (error) {
    await cleanupPrepared(preparedItems);
    throw error;
  }
}

async function cleanupPrepared(items) {
  const failures = [];
  for (const item of items ?? []) {
    try {
      await item.registry.closeAll("run cleanup");
    } catch (error) {
      failures.push(error);
    }
    try {
      await item.sandbox.dispose();
    } catch (error) {
      failures.push(error);
    }
  }
  if (failures.length > 0) throw new AggregateError(failures, "Scenario cleanup failed");
}

function disposition(state, scenario, reason) {
  if (state === "O") return { kind: "oracle-executed" };
  if (state === "R") {
    return { kind: "rust-regression", regressionReference: scenario.regressionReference };
  }
  if (state === "D") return { kind: "dual-product" };
  if (state === "P") {
    return { kind: "product-divergence", divergenceReference: scenario.divergenceReference };
  }
  if (state === "Failed") return { kind: "failed", reason: reason ?? "semantic output differs" };
  return {
    kind: "blocked",
    reason: reason ?? "complete product output could not be observed",
    unblockAction: "rerun the exact cell with an available bounded product transport",
  };
}

function explicitScenarioSuccess(normalized) {
  return isPlainObject(normalized) && normalized.succeeded === true;
}

export function classifyProductDivergence({
  healthy,
  blocked,
  observationFailed,
  semanticSucceeded = true,
  semanticFailed = false,
  projectedRegressionReference,
  declaredRegressionReference,
}) {
  if (blocked || observationFailed) {
    return {
      state: "Blocked",
      reason: "The Rust product output could not be observed completely",
    };
  }
  const regressionCovered = semanticSucceeded === false &&
    semanticFailed === true &&
    typeof projectedRegressionReference === "string" &&
    projectedRegressionReference === declaredRegressionReference;
  if (!healthy || (!semanticSucceeded && !regressionCovered)) {
    return {
      state: "Failed",
      reason: "The Rust product did not produce complete successful semantic evidence",
    };
  }
  return { state: "P", reason: undefined };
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
    evidence: copyJson(entry.evidence),
  };
  if (entry.comparison !== undefined) result.comparison = copyJson(entry.comparison);
  if (entry.failureManifest !== undefined) result.failureManifest = copyJson(entry.failureManifest);
  return result;
}

async function publishBaselineFailure(options, entry, oracle) {
  const body = {
    schemaVersion: 1,
    kind: "baseline-failure-manifest",
    coverageKind: "non-receipt",
    runId: options.runId,
    mode: "baseline",
    cell: entry.cell,
    state: entry.state,
    disposition: entry.disposition,
    oracle: {
      path: options.oraclePath,
      sha256: options.oracleSha256,
      cell: oracle.cell,
    },
    evidence: entry.evidence,
  };
  const published = await writeRawArtifact({
    runDirectory: options.runDirectory,
    path: `semantic/${evidenceStem(entry.cell)}.baseline-failure.json`,
    data: `${JSON.stringify(body, null, 2)}\n`,
  });
  return Object.freeze({ kind: "baseline-failure-manifest", ...published });
}

async function prepareRun(mode, rawOptions) {
  const options = normalizeOptions(mode, rawOptions);
  try {
    options.manifest = await readStableManifest(options);
    deriveManifestCoverage(options);
    validateDrivers(options);
    await refreshRunIdentity(options);
    await resolveScenarioCallbacks(options);
    await loadVerifiedFixtureModules(options);
    await refreshRunIdentity(options);
    let oracle;
    if (mode === "baseline") {
      oracle = await readStableOracle(options.oracle);
      options.oracleRoot = oracle.root;
      options.oraclePath = oracle.path;
      options.oracleSha256 = oracle.sha256;
      options.oracleCaptures = validateCaptureBundle(oracle.value, options);
    }
    await assertFreshAndDistinct(
      options.finalRunDirectory,
      options.sandboxRoot,
      mode === "baseline" ? oracle.root : undefined,
    );
    options.publication = await createPublication(options.finalRunDirectory, options.runId);
    options.runDirectory = options.publication.stage;
    await prepareScenarios(options);
    await refreshRunIdentity(options);
    return options;
  } catch (error) {
    return failRun(options, error);
  }
}

async function finishRun(options, result) {
  await refreshRunIdentity(options);
  await publishRunDirectory(options.publication);
  return deepFreeze(result);
}

async function failRun(options, error) {
  const primaryError = error instanceof RunModeError
    ? error
    : new RunModeError("ERR_RUN_FAILURE", "Run operation failed closed", { cause: error });
  const failures = [];
  await collectCleanupFailure(failures, "scenario resource cleanup", () =>
    cleanupPrepared(options.preparedItems));
  await abortPublication(options.publication, failures);
  await collectCleanupFailure(failures, "scenario sandbox cleanup", () =>
    rm(options.sandboxRoot, { recursive: true, force: true }));
  if (failures.length > 0) throw cleanupFailure(primaryError, failures);
  throw primaryError;
}

/**
 * Compare current Rust products to one reviewed, hash-bound checked-in Legacy capture.
 */
export async function runBaseline(rawOptions) {
  const options = await prepareRun("baseline", rawOptions);
  const cells = [];
  try {
    await refreshRunIdentity(options);
    for (const case_ of options.preparedCases) {
      const oracle = options.oracleCaptures.get(cohortKey(case_.scenarios[0].scenario.cell));
      for (const prepared of case_.scenarios) {
        const execution = await executeScenario(options, prepared);
        const baselineReference = await writeRawArtifact({
          runDirectory: options.runDirectory,
          path: `semantic/${evidenceStem(execution.scenario.cell)}.baseline-reference.json`,
          data: `${JSON.stringify({
            kind: "baseline-reference",
            captureKind: "legacy-pi-core-oracle-capture",
            capturePath: options.oraclePath,
            captureSha256: options.oracleSha256,
            legacyCell: oracle.cell,
          }, null, 2)}\n`,
        });
        execution.evidence.semantic.push(
          evidenceReference(execution.scenario.cell.endpoint, "baseline-reference", baselineReference),
        );
        let state;
        let comparison;
        let reason;
        if (execution.observationFailure !== undefined) {
          state = "Blocked";
          reason = "Rust semantic output could not be observed safely";
        } else if (blockedResult(execution.result)) {
          state = "Blocked";
          reason = "Rust product output was incomplete or unavailable";
        } else if (!healthyResult(execution.result)) {
          state = "Failed";
          reason = "Rust product exited without a complete successful result";
        } else {
          try {
            comparison = compareScenarioCell(
              oracle.semantic,
              execution.normalized,
              execution.scenario.comparisonContract,
            );
            execution.evidence.semantic.push(
              await publishComparison(options, execution.scenario, comparison),
            );
            state = comparison.equal ? "R" : "Failed";
            reason = comparison.equal ? undefined : "Rust semantic output differs from the reviewed oracle";
          } catch {
            execution.evidence.semantic.push(
              await publishObservationFailure(options, execution.scenario, "comparison-failed"),
            );
            state = "Blocked";
            reason = "Rust semantic output could not be compared safely";
          }
        }
        cells.push({
          cell: execution.scenario.cell,
          scenario: execution.scenario,
          state,
          disposition: disposition(state, execution.scenario, reason),
          evidence: execution.evidence,
          comparison,
          oracle,
        });
      }
    }
    await refreshRunIdentity(options);
    let index;
    if (cells.every(({ state }) => state !== "Failed")) {
      index = await publishReceipts(options, cells);
    } else {
      for (const entry of cells.filter(({ state }) => state === "Failed")) {
        entry.failureManifest = await publishBaselineFailure(options, entry, entry.oracle);
      }
    }
    const result = {
      mode: "baseline",
      runId: options.runId,
      cells: cells.map(resultCell),
      ...(index === undefined ? {} : { index }),
    };
    await refreshRunIdentity(options);
    await cleanupPrepared(options.preparedItems);
    await rm(options.sandboxRoot, { recursive: true, force: true });
    return await finishRun(options, result);
  } catch (error) {
    return failRun(options, error);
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
    comparisonContract: execution.scenario.comparisonContract,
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
    await refreshRunIdentity(options);
    for (const case_ of options.preparedCases) {
      executions.push(await executeScenario(options, case_.scenarios[0]));
    }
    const allHealthy = executions.every(
      ({ result, observationFailure }) => healthyResult(result) && observationFailure === undefined,
    );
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
    const cells = executions.map((execution) => {
      const state = healthyResult(execution.result) && execution.observationFailure === undefined
        ? "O"
        : "Blocked";
      if (oracleCapture !== undefined) {
        execution.evidence.semantic.push(
          evidenceReference("legacy-node", "oracle-capture", oracleCapture),
        );
      }
      return {
        cell: execution.scenario.cell,
        scenario: execution.scenario,
        state,
        disposition: disposition(
          state,
          execution.scenario,
          state === "Blocked" ? "Legacy oracle output was incomplete or unavailable" : undefined,
        ),
        evidence: execution.evidence,
      };
    });
    await refreshRunIdentity(options);
    const index = await publishReceipts(options, cells);
    const result = {
      mode: "capture",
      runId: options.runId,
      cells: cells.map(resultCell),
      index,
      ...(oracleCapture === undefined ? {} : { oracleCapture }),
    };
    await refreshRunIdentity(options);
    await cleanupPrepared(options.preparedItems);
    await rm(options.sandboxRoot, { recursive: true, force: true });
    return await finishRun(options, result);
  } catch (error) {
    return failRun(options, error);
  }
}

/**
 * Execute fresh Legacy and every selected non-ACP Rust endpoint in one run.
 */
export async function runFormal(rawOptions) {
  const options = await prepareRun("formal", rawOptions);
  const cells = [];
  try {
    await refreshRunIdentity(options);
    for (const case_ of options.preparedCases) {
      const executions = [];
      for (const prepared of case_.scenarios) executions.push(await executeScenario(options, prepared));
      const divergenceExecutions = executions.filter(
        ({ scenario }) => scenario.cell.acceptanceKind === "product-divergence",
      );
      for (const execution of divergenceExecutions) {
        const outcome = classifyProductDivergence({
          healthy: healthyResult(execution.result),
          blocked: blockedResult(execution.result),
          observationFailed: execution.observationFailure !== undefined,
          semanticSucceeded: explicitScenarioSuccess(execution.normalized),
          semanticFailed: execution.normalized?.succeeded === false,
          projectedRegressionReference: execution.normalized?.regressionReference,
          declaredRegressionReference: execution.scenario.regressionReference,
        });
        cells.push({
          cell: execution.scenario.cell,
          scenario: execution.scenario,
          state: outcome.state,
          disposition: disposition(outcome.state, execution.scenario, outcome.reason),
          evidence: execution.evidence,
        });
      }
      const dualExecutions = executions.filter(({ scenario }) => scenario.cell.acceptanceKind === "dual");
      if (dualExecutions.length === 0) continue;
      const legacy = dualExecutions.find(({ scenario }) => scenario.cell.endpoint === "legacy-node");
      const rust = dualExecutions.filter(({ scenario }) => scenario.cell.endpoint !== "legacy-node");
      const evidence = {
        raw: dualExecutions.flatMap((execution) => execution.evidence.raw),
        semantic: dualExecutions.flatMap((execution) => execution.evidence.semantic),
      };
      const hasObservationFailure = dualExecutions.some(
        ({ observationFailure }) => observationFailure !== undefined,
      );
      const hasBlocked = dualExecutions.some(({ result }) => blockedResult(result));
      const hasFailedProcess = dualExecutions.some(
        ({ result }) => !healthyResult(result) && !blockedResult(result),
      );
      const comparisons = new Map();
      let comparisonFailed = false;
      let allEqual = !hasObservationFailure && !hasBlocked && !hasFailedProcess;
      if (allEqual) {
        for (const execution of rust) {
          try {
            const comparison = compareScenarioCell(
              legacy.normalized,
              execution.normalized,
              execution.scenario.comparisonContract,
            );
            comparisons.set(execution.scenario.cell.endpoint, comparison);
            evidence.semantic.push(await publishComparison(options, execution.scenario, comparison));
            allEqual &&= comparison.equal;
          } catch {
            comparisonFailed = true;
            evidence.semantic.push(
              await publishObservationFailure(options, execution.scenario, "comparison-failed"),
            );
          }
        }
      }
      const state = hasObservationFailure || hasBlocked || comparisonFailed
        ? "Blocked"
        : allEqual
          ? "D"
          : "Failed";
      const reason = state === "Blocked"
        ? "A required formal product output could not be observed completely"
        : hasFailedProcess
          ? "A required formal product exited without a complete successful result"
          : allEqual
            ? undefined
            : "Fresh Legacy and Rust semantic output differ";
      for (const execution of dualExecutions) {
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
    await refreshRunIdentity(options);
    const index = await publishReceipts(options, cells);
    const result = {
      mode: "formal",
      runId: options.runId,
      cells: cells.map(resultCell),
      index,
    };
    await refreshRunIdentity(options);
    await cleanupPrepared(options.preparedItems);
    await rm(options.sandboxRoot, { recursive: true, force: true });
    return await finishRun(options, result);
  } catch (error) {
    return failRun(options, error);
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

async function hashesForNames(repositoryRoot, names) {
  return Promise.all(names.map(async (name) => ({
    name,
    sha256: await sha256File(join(repositoryRoot, ...name.split("/"))),
  })));
}

async function cliMain(arguments_) {
  const { mode, values } = parseCli(arguments_);
  const commonRequired = ["--manifest", "--scenario", "--receipt-dir"];
  const artifactRequired = ["--legacy-dir", "--rust-cli", "--node-cli", "--native-binding"];
  const missingCommon = commonRequired.filter((name) => !Object.hasOwn(values, name));
  if (missingCommon.length > 0) fail("ERR_RUN_CLI", `missing required argument ${missingCommon[0]}`);
  const missingArtifacts = artifactRequired.filter((name) => !Object.hasOwn(values, name));
  if (missingArtifacts.length > 0) {
    return blockedCli(
      mode,
      "complete verified receipt artifact prerequisites are missing",
      "provide --legacy-dir, --rust-cli, --node-cli, and --native-binding",
    );
  }

  const repositoryRoot = resolve(fileURLToPath(new URL("../../..", import.meta.url)));
  const manifestPath = resolve(values["--manifest"]);
  const manifest = await loadManifest(manifestPath);
  const scenarioDefinition = manifest.scenarios.find(({ id }) => id === values["--scenario"]);
  if (scenarioDefinition === undefined) fail("ERR_RUN_CLI", "requested scenario is not declared by the manifest");
  const allCells = expandRequiredCells(manifest).filter(
    (cell) => cell.scenarioId === scenarioDefinition.id && cell.platform === PLATFORM,
  );
  const selectedCells = selectModeCells(mode, allCells);
  if (selectedCells.length === 0) {
    return blockedCli(
      mode,
      "the requested scenario has no applicable cells on this platform",
      "run the declared platform shard",
    );
  }
  const projectorReference = `conformance/legacy-pi-core/scenarios/${scenarioDefinition.id}.mjs`;
  let scenarioModule;
  try {
    scenarioModule = await loadVerifiedScenarioModule(repositoryRoot, projectorReference);
  } catch {
    return blockedCli(
      mode,
      "the declared scenario implementation is unavailable",
      "add the scenario module with its createScenario(cell) contract",
    );
  }
  const exportName = scenarioDefinition.id.replaceAll("-", "_");
  const definition = scenarioModule.namespace[exportName];
  if (!isPlainObject(definition) || typeof definition.createScenario !== "function") {
    return blockedCli(
      mode,
      "the declared scenario implementation does not expose createScenario(cell)",
      "implement the Task 6 scenario construction contract",
    );
  }
  const scenarioValues = await Promise.all(selectedCells.map(async (cell) => ({
    ...await definition.createScenario({ cell: { ...cell }, mode }),
    cell: { ...cell },
    ...(cell.acceptanceKind === "product-divergence"
      ? { divergenceReference: scenarioDefinition.divergence }
      : {}),
    projectorReference,
  })));
  await refreshVerifiedScenarioModule(repositoryRoot, scenarioModule);
  const byCohort = new Map();
  for (const scenario of scenarioValues) {
    const key = cohortKey(scenario.cell);
    const values_ = byCohort.get(key) ?? [];
    values_.push(scenario);
    byCohort.set(key, values_);
  }
  const cases = [...byCohort.values()].map((scenarios) => ({ scenarios }));
  const validatedCases = validateCases(cases);
  for (const case_ of validatedCases) {
    for (const scenario of case_.scenarios) {
      selectedModuleExport(scenarioModule, scenario.projectorExport, "Scenario projector export");
      if (scenario.prepareExport !== undefined) {
        selectedModuleExport(scenarioModule, scenario.prepareExport, "Scenario prepare export");
      }
    }
  }
  await refreshVerifiedScenarioModule(repositoryRoot, scenarioModule);
  const artifacts = await resolveArtifacts({
    repositoryRoot,
    legacyDir: values["--legacy-dir"],
    rustCli: values["--rust-cli"],
    nodeCli: values["--node-cli"],
    nativeBinding: values["--native-binding"],
    formal: mode === "formal",
  });
  const selectedEndpoints = [...new Set(selectedCells.map(({ endpoint }) => endpoint))];
  const drivers = Object.create(null);
  for (const endpoint of selectedEndpoints) {
    if (endpoint === "legacy-node") {
      drivers[endpoint] = await createLegacyDriver({ legacyDir: artifacts.legacyDir });
    } else if (endpoint === "rust-standalone") {
      drivers[endpoint] = await createRustStandaloneDriver({
        repositoryRoot: artifacts.repositoryRoot,
        rustCli: artifacts.rustCli,
      });
    } else if (endpoint === "rust-node") {
      drivers[endpoint] = await createRustNodeDriver({
        repositoryRoot: artifacts.repositoryRoot,
        nodeCli: artifacts.nodeCli,
        nativeBinding: artifacts.nativeBinding,
      });
    }
  }
  const nameOptions = {
    manifest,
    cases: cases.map((case_) => ({
      definition: scenarioDefinition,
      scenarios: case_.scenarios,
    })),
  };
  const names = expectedProvenanceNames(nameOptions);
  const [fixtureHashes, driverHashes] = await Promise.all([
    hashesForNames(repositoryRoot, names.fixtures),
    hashesForNames(repositoryRoot, names.drivers),
  ]);
  const runDirectory = resolve(values["--receipt-dir"]);
  const options = {
    runId: basename(runDirectory),
    runDirectory,
    sandboxRoot: `${runDirectory}.sandboxes`,
    cases,
    drivers,
    requiredCells: selectedCells,
    artifacts,
    manifestPath,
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
