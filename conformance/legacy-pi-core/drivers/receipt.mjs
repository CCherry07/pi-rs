import { createHash, randomUUID } from "node:crypto";
import { constants } from "node:fs";
import {
  lstat,
  mkdir,
  open,
  readdir,
  realpath,
  rename,
  unlink,
} from "node:fs/promises";
import {
  basename,
  isAbsolute,
  join,
  posix,
  relative,
  sep,
  win32,
} from "node:path";

import { LEGACY_ORACLE_COMMIT } from "./manifest.mjs";

const noFollow = constants.O_NOFOLLOW ?? 0;

export const EVIDENCE_STATES = Object.freeze(["S", "O", "R", "D", "P", "Blocked", "Failed"]);

const evidenceStateSet = new Set(EVIDENCE_STATES);
const modes = new Set(["baseline", "capture", "formal"]);
const platforms = new Set(["linux", "macos", "windows"]);
const endpoints = new Set(["legacy-node", "rust-standalone", "rust-node", "rust-acp"]);
const acceptanceKinds = new Set(["dual", "product-divergence"]);

/**
 * @typedef {"S" | "O" | "R" | "D" | "P" | "Blocked" | "Failed"} EvidenceState
 * @typedef {"baseline" | "capture" | "formal"} ReceiptMode
 * @typedef {"legacy-node" | "rust-standalone" | "rust-node" | "rust-acp"} Endpoint
 *
 * @typedef {object} RequiredCell
 * @property {string} scenarioId
 * @property {string} variantId
 * @property {Endpoint} endpoint
 * @property {"linux" | "macos" | "windows"} platform
 * @property {"dual" | "product-divergence"} acceptanceKind
 *
 * @typedef {object} NamedHash
 * @property {string} name
 * @property {string} sha256
 *
 * @typedef {object} VerifiedArtifact
 * @property {string} path
 * @property {string} sha256
 *
 * @typedef {object} SourceIdentity
 * @property {string} commit
 * @property {boolean} dirty
 *
 * @typedef {SourceIdentity & {expectedCommit: string, matchesExpectedCommit: boolean}} LegacySourceIdentity
 *
 * @typedef {object} ArtifactSet
 * @property {string} repositoryRoot
 * @property {string} legacyDir
 * @property {VerifiedArtifact} rustCli
 * @property {VerifiedArtifact} nodeCli
 * @property {VerifiedArtifact} nativeBinding
 * @property {SourceIdentity} rust
 * @property {LegacySourceIdentity} legacy
 *
 * @typedef {object} EvidenceInput
 * @property {Endpoint} endpoint
 * @property {string} path
 * @property {string} [sha256] Ignored and freshly computed.
 * @property {number} [bytes] Ignored and freshly computed.
 *
 * @typedef {object} CellReceiptDraft
 * @property {string} runId
 * @property {ReceiptMode} mode
 * @property {RequiredCell} cell
 * @property {string} scenarioGroup
 * @property {string} manifestSha256
 * @property {NamedHash[]} fixtureHashes
 * @property {NamedHash[]} driverHashes
 * @property {{raw: EvidenceInput[], semantic: EvidenceInput[]}} evidence
 * @property {EvidenceState} state
 * @property {object} disposition Closed state-specific shape defined by receipt.schema.json.
 *
 * @typedef {object} RawArtifactWriteOptions
 * @property {string} runDirectory
 * @property {string} path
 * @property {string | Uint8Array | AsyncIterable<string | Uint8Array>} data
 *
 * @typedef {object} CellReceiptWriteOptions
 * @property {string} runDirectory
 * @property {RequiredCell[]} requiredCells Exact same-platform run shard.
 * @property {ArtifactSet} artifacts
 * @property {CellReceiptDraft} receipt
 *
 * @typedef {{runDirectory: string, path: string}} CellReceiptReadOptions
 * @typedef {{runDirectory: string, requiredCells: RequiredCell[]}} RunIndexFinalizeOptions
 * @typedef {{runDirectory: string, markers: string[], chunkSize?: number}} SecretScanOptions
 */

export class ReceiptError extends Error {
  constructor(code, message) {
    super(message);
    this.name = "ReceiptError";
    this.code = code;
  }
}

export class ReceiptSecretError extends ReceiptError {
  constructor(counts) {
    super("ERR_RECEIPT_SECRET", "Receipt evidence contains a configured secret marker");
    this.name = "ReceiptSecretError";
    this.counts = Object.freeze({ ...counts });
  }
}

function receiptError(code, message) {
  return new ReceiptError(code, message);
}

function validationError(message) {
  return receiptError("ERR_RECEIPT_VALIDATION", `Invalid receipt: ${message}`);
}

function isPlainObject(value) {
  if (value === null || typeof value !== "object" || Array.isArray(value)) return false;
  const prototype = Object.getPrototypeOf(value);
  return prototype === Object.prototype || prototype === null;
}

function requireObject(value, location) {
  if (!isPlainObject(value)) throw validationError(`${location} must be an object`);
}

function requireExactProperties(value, properties, location) {
  const allowed = new Set(properties);
  const extra = Object.keys(value).find((property) => !allowed.has(property));
  if (extra !== undefined) throw validationError(`${location} has unknown property ${extra}`);
  const missing = properties.find((property) => !Object.hasOwn(value, property));
  if (missing !== undefined) throw validationError(`${location} is missing property ${missing}`);
}

function requireNonEmptyString(value, location) {
  if (typeof value !== "string" || value.length === 0) {
    throw validationError(`${location} must be a non-empty string`);
  }
  return value;
}

function requireBoolean(value, location) {
  if (typeof value !== "boolean") throw validationError(`${location} must be a boolean`);
  return value;
}

function requireSha256(value, location) {
  if (typeof value !== "string" || !/^[0-9a-f]{64}$/.test(value)) {
    throw validationError(`${location} must be a lowercase SHA-256 digest`);
  }
  return value;
}

function requireGitCommit(value, location) {
  if (typeof value !== "string" || !/^[0-9a-f]{40}$/.test(value)) {
    throw validationError(`${location} must be a lowercase Git commit`);
  }
  return value;
}

function requireEnum(value, allowed, location) {
  if (!allowed.has(value)) throw validationError(`${location} has unsupported value ${String(value)}`);
  return value;
}

function requireNonNegativeInteger(value, location) {
  if (!Number.isSafeInteger(value) || value < 0) {
    throw validationError(`${location} must be a non-negative safe integer`);
  }
  return value;
}

function isContained(root, candidate) {
  const child = relative(root, candidate);
  return child === "" || (!isAbsolute(child) && child !== ".." && !child.startsWith(`..${sep}`));
}

function validateRunRelativePath(value, expectedDirectory) {
  if (typeof value !== "string" || value.length === 0 || value.includes("\0")) {
    throw receiptError("ERR_RECEIPT_PATH", "Evidence path must be a non-empty run-relative path");
  }
  if (
    value.includes("\\") ||
    posix.isAbsolute(value) ||
    win32.isAbsolute(value) ||
    posix.normalize(value) !== value
  ) {
    throw receiptError("ERR_RECEIPT_PATH", "Evidence path must use canonical run-relative POSIX syntax");
  }
  const segments = value.split("/");
  if (segments.some((segment) => segment.length === 0 || segment === "." || segment === "..")) {
    throw receiptError("ERR_RECEIPT_PATH", "Evidence path must stay within the current run");
  }
  if (expectedDirectory !== undefined && segments[0] !== expectedDirectory) {
    throw receiptError(
      "ERR_RECEIPT_PATH",
      `Evidence path must be stored under ${expectedDirectory}/`,
    );
  }
  return segments;
}

async function ensureRunRoot(runDirectory) {
  if (typeof runDirectory !== "string" || runDirectory.length === 0) {
    throw receiptError("ERR_RECEIPT_PATH", "runDirectory must be a non-empty path");
  }
  try {
    const existing = await lstat(runDirectory);
    if (existing.isSymbolicLink() || !existing.isDirectory()) {
      throw receiptError("ERR_RECEIPT_PATH", "runDirectory must be a real directory");
    }
  } catch (error) {
    if (error?.code !== "ENOENT") throw error;
    await mkdir(runDirectory, { recursive: true });
  }
  return realpath(runDirectory);
}

async function ensureRealDirectory(parent, segment, root) {
  const candidate = join(parent, segment);
  try {
    const status = await lstat(candidate);
    if (status.isSymbolicLink() || !status.isDirectory()) {
      throw receiptError("ERR_RECEIPT_PATH", "Evidence parent must contain real directories only");
    }
  } catch (error) {
    if (error?.code !== "ENOENT") throw error;
    try {
      await mkdir(candidate);
    } catch (mkdirError) {
      if (mkdirError?.code !== "EEXIST") throw mkdirError;
    }
    const status = await lstat(candidate);
    if (status.isSymbolicLink() || !status.isDirectory()) {
      throw receiptError("ERR_RECEIPT_PATH", "Evidence parent must contain real directories only");
    }
  }
  const canonical = await realpath(candidate);
  if (!isContained(root, canonical)) {
    throw receiptError("ERR_RECEIPT_PATH", "Evidence path must stay within the current run");
  }
  return canonical;
}

async function resolveCreateTarget(runDirectory, relativePath, expectedDirectory) {
  const segments = validateRunRelativePath(relativePath, expectedDirectory);
  const root = await ensureRunRoot(runDirectory);
  let parent = root;
  for (const segment of segments.slice(0, -1)) {
    parent = await ensureRealDirectory(parent, segment, root);
  }
  return { root, parent, target: join(parent, segments.at(-1)) };
}

function sameIdentity(left, right) {
  return left.dev === right.dev && left.ino === right.ino;
}

function sameFileSnapshot(left, right) {
  return (
    sameIdentity(left, right) &&
    left.size === right.size &&
    left.mtimeNs === right.mtimeNs &&
    left.ctimeNs === right.ctimeNs
  );
}

async function pathExists(path) {
  try {
    await lstat(path);
    return true;
  } catch (error) {
    if (error?.code === "ENOENT") return false;
    throw error;
  }
}

async function syncDirectory(path) {
  let handle;
  try {
    handle = await open(path, constants.O_RDONLY);
    await handle.sync();
  } catch (error) {
    if (!["EINVAL", "ENOTSUP", "EISDIR"].includes(error?.code)) throw error;
  } finally {
    await handle?.close();
  }
}

async function removeOwnedLock(lockPath, identity) {
  try {
    const current = await lstat(lockPath, { bigint: true });
    if (sameIdentity(current, identity)) await unlink(lockPath);
  } catch (error) {
    if (error?.code !== "ENOENT") throw error;
  }
}

async function createOnlyAtomic({ parent, target, writeTemporary }) {
  const lockPath = `${target}.lock`;
  let lockHandle;
  let lockIdentity;
  let temporaryPath;
  let temporaryHandle;
  let published = false;

  try {
    try {
      lockHandle = await open(lockPath, constants.O_CREAT | constants.O_EXCL | constants.O_WRONLY, 0o600);
    } catch (error) {
      if (error?.code === "EEXIST") {
        throw receiptError("ERR_RECEIPT_EXISTS", "The requested immutable artifact is already reserved");
      }
      throw error;
    }
    lockIdentity = await lockHandle.stat({ bigint: true });
    await lockHandle.writeFile(randomUUID(), "utf8");
    await lockHandle.sync();

    if (await pathExists(target)) {
      throw receiptError("ERR_RECEIPT_EXISTS", "The requested immutable artifact already exists");
    }

    temporaryPath = join(
      parent,
      `.${basename(target)}.${process.pid}.${randomUUID()}.tmp`,
    );
    temporaryHandle = await open(
      temporaryPath,
      constants.O_CREAT | constants.O_EXCL | constants.O_WRONLY | noFollow,
      0o600,
    );
    const result = await writeTemporary(temporaryHandle);
    await temporaryHandle.sync();
    await temporaryHandle.close();
    temporaryHandle = undefined;

    if (await pathExists(target)) {
      throw receiptError("ERR_RECEIPT_EXISTS", "The requested immutable artifact already exists");
    }
    const currentParent = await realpath(parent);
    if (currentParent !== parent) {
      throw receiptError("ERR_RECEIPT_PATH", "Evidence parent changed during publication");
    }
    await rename(temporaryPath, target);
    published = true;
    await syncDirectory(parent);
    return result;
  } finally {
    await temporaryHandle?.close().catch(() => {});
    if (!published && temporaryPath !== undefined) {
      await unlink(temporaryPath).catch((error) => {
        if (error?.code !== "ENOENT") throw error;
      });
    }
    await lockHandle?.close().catch(() => {});
    if (lockIdentity !== undefined) await removeOwnedLock(lockPath, lockIdentity);
  }
}

function toBuffer(chunk) {
  if (typeof chunk === "string") return Buffer.from(chunk);
  if (Buffer.isBuffer(chunk)) return chunk;
  if (chunk instanceof Uint8Array) {
    return Buffer.from(chunk.buffer, chunk.byteOffset, chunk.byteLength);
  }
  throw receiptError(
    "ERR_RECEIPT_INPUT",
    "Raw artifact data must contain strings or byte arrays",
  );
}

async function* rawChunks(data) {
  if (typeof data === "string" || data instanceof Uint8Array) {
    yield toBuffer(data);
    return;
  }
  if (data !== null && typeof data === "object" && Symbol.asyncIterator in data) {
    for await (const chunk of data) yield toBuffer(chunk);
    return;
  }
  throw receiptError(
    "ERR_RECEIPT_INPUT",
    "Raw artifact data must be a string, byte array, or async iterable",
  );
}

async function writeAll(handle, buffer) {
  let offset = 0;
  while (offset < buffer.length) {
    const { bytesWritten } = await handle.write(buffer, offset, buffer.length - offset);
    if (bytesWritten === 0) throw new Error("Unable to make progress writing raw artifact");
    offset += bytesWritten;
  }
}

function cellKey(cell) {
  return [cell.scenarioId, cell.variantId, cell.endpoint, cell.platform].join("/");
}

function validateRequiredCell(value, location = "cell") {
  requireObject(value, location);
  requireExactProperties(
    value,
    ["scenarioId", "variantId", "endpoint", "platform", "acceptanceKind"],
    location,
  );
  const cell = {
    scenarioId: requireNonEmptyString(value.scenarioId, `${location}.scenarioId`),
    variantId: requireNonEmptyString(value.variantId, `${location}.variantId`),
    endpoint: requireEnum(value.endpoint, endpoints, `${location}.endpoint`),
    platform: requireEnum(value.platform, platforms, `${location}.platform`),
    acceptanceKind: requireEnum(
      value.acceptanceKind,
      acceptanceKinds,
      `${location}.acceptanceKind`,
    ),
  };
  if (cell.endpoint === "rust-acp" && cell.acceptanceKind !== "product-divergence") {
    throw validationError(`${location} ACP endpoint must use product-divergence acceptance`);
  }
  return cell;
}

function validateRequiredCells(value) {
  if (!Array.isArray(value) || value.length === 0) {
    throw validationError("requiredCells must be a non-empty array");
  }
  const cells = value.map((cell, index) => validateRequiredCell(cell, `requiredCells[${index}]`));
  const keys = new Set();
  for (const cell of cells) {
    const key = cellKey(cell);
    if (keys.has(key)) throw validationError(`requiredCells contains duplicate cell ${key}`);
    keys.add(key);
  }
  const platform = cells[0].platform;
  if (cells.some((cell) => cell.platform !== platform)) {
    throw receiptError("ERR_RECEIPT_SHARD", "Required cells must describe exactly one platform shard");
  }
  return cells;
}

function normalizeNamedHashes(value, location) {
  if (!Array.isArray(value) || value.length === 0) {
    throw validationError(`${location} must be a non-empty array`);
  }
  const seen = new Set();
  const hashes = value.map((entry, index) => {
    const entryLocation = `${location}[${index}]`;
    requireObject(entry, entryLocation);
    requireExactProperties(entry, ["name", "sha256"], entryLocation);
    const name = requireNonEmptyString(entry.name, `${entryLocation}.name`);
    validateRunRelativePath(name);
    if (seen.has(name)) throw validationError(`${location} contains duplicate name ${name}`);
    seen.add(name);
    return { name, sha256: requireSha256(entry.sha256, `${entryLocation}.sha256`) };
  });
  return hashes.sort((left, right) => left.name.localeCompare(right.name));
}

function normalizeSourceIdentity(value, location) {
  requireObject(value, location);
  requireExactProperties(value, ["commit", "dirty"], location);
  return {
    commit: requireGitCommit(value.commit, `${location}.commit`),
    dirty: requireBoolean(value.dirty, `${location}.dirty`),
  };
}

function normalizeLegacySourceIdentity(value, location) {
  requireObject(value, location);
  requireExactProperties(
    value,
    ["commit", "dirty", "expectedCommit", "matchesExpectedCommit"],
    location,
  );
  return {
    commit: requireGitCommit(value.commit, `${location}.commit`),
    dirty: requireBoolean(value.dirty, `${location}.dirty`),
    expectedCommit: requireGitCommit(value.expectedCommit, `${location}.expectedCommit`),
    matchesExpectedCommit: requireBoolean(
      value.matchesExpectedCommit,
      `${location}.matchesExpectedCommit`,
    ),
  };
}

function relativeProductPath(root, candidate, location) {
  requireNonEmptyString(root, `${location}.sourceRoot`);
  requireNonEmptyString(candidate, `${location}.path`);
  if (!isAbsolute(root) || !isAbsolute(candidate) || !isContained(root, candidate)) {
    throw validationError(`${location}.path must stay within its verified source root`);
  }
  const relativePath = relative(root, candidate).split(sep).join("/");
  validateRunRelativePath(relativePath);
  return relativePath;
}

function normalizeArtifact(value, repositoryRoot, location) {
  requireObject(value, location);
  requireExactProperties(value, ["path", "sha256"], location);
  return {
    path: relativeProductPath(repositoryRoot, value.path, location),
    sha256: requireSha256(value.sha256, `${location}.sha256`),
  };
}

function normalizeArtifactSet(value) {
  requireObject(value, "artifacts");
  const repositoryRoot = requireNonEmptyString(value.repositoryRoot, "artifacts.repositoryRoot");
  requireNonEmptyString(value.legacyDir, "artifacts.legacyDir");
  return {
    sources: {
      rust: normalizeSourceIdentity(value.rust, "artifacts.rust"),
      legacy: normalizeLegacySourceIdentity(value.legacy, "artifacts.legacy"),
    },
    artifacts: {
      rustCli: normalizeArtifact(value.rustCli, repositoryRoot, "artifacts.rustCli"),
      nodeCli: normalizeArtifact(value.nodeCli, repositoryRoot, "artifacts.nodeCli"),
      nativeBinding: normalizeArtifact(
        value.nativeBinding,
        repositoryRoot,
        "artifacts.nativeBinding",
      ),
    },
  };
}

async function resolveExistingEvidence(runDirectory, relativePath, expectedDirectory) {
  const segments = validateRunRelativePath(relativePath, expectedDirectory);
  const root = await ensureRunRoot(runDirectory);
  let current = root;
  let status;
  for (const [index, segment] of segments.entries()) {
    const candidate = join(current, segment);
    try {
      status = await lstat(candidate, { bigint: true });
    } catch {
      throw receiptError("ERR_RECEIPT_EVIDENCE", "Referenced evidence is missing or unreadable");
    }
    if (status.isSymbolicLink()) {
      throw receiptError("ERR_RECEIPT_PATH", "Evidence references may not traverse symbolic links");
    }
    const final = index === segments.length - 1;
    if ((!final && !status.isDirectory()) || (final && !status.isFile())) {
      throw receiptError("ERR_RECEIPT_EVIDENCE", "Referenced evidence must be a regular file");
    }
    current = await realpath(candidate);
    if (!isContained(root, current)) {
      throw receiptError("ERR_RECEIPT_PATH", "Evidence path must stay within the current run");
    }
  }
  return { path: current, status };
}

async function stableFileEvidence(runDirectory, relativePath, expectedDirectory, collectBytes) {
  const resolved = await resolveExistingEvidence(runDirectory, relativePath, expectedDirectory);
  let handle;
  try {
    handle = await open(resolved.path, constants.O_RDONLY | noFollow);
    const before = await handle.stat({ bigint: true });
    if (!before.isFile() || !sameFileSnapshot(before, resolved.status)) {
      throw receiptError("ERR_RECEIPT_EVIDENCE", "Referenced evidence changed during verification");
    }
    const hash = createHash("sha256");
    let contents;
    if (collectBytes) {
      contents = await handle.readFile();
      hash.update(contents);
    } else {
      const stream = handle.createReadStream({ autoClose: false });
      for await (const chunk of stream) hash.update(chunk);
    }
    const after = await handle.stat({ bigint: true });
    const pathStatus = await lstat(resolved.path, { bigint: true });
    if (!sameFileSnapshot(before, after) || !sameFileSnapshot(after, pathStatus)) {
      throw receiptError("ERR_RECEIPT_EVIDENCE", "Referenced evidence changed during verification");
    }
    const bytes = Number(after.size);
    if (!Number.isSafeInteger(bytes)) {
      throw receiptError("ERR_RECEIPT_EVIDENCE", "Referenced evidence is too large to index safely");
    }
    return { sha256: hash.digest("hex"), bytes, contents };
  } finally {
    await handle?.close();
  }
}

function validateEvidenceInput(value, location) {
  requireObject(value, location);
  const allowed = ["endpoint", "path", "sha256", "bytes"];
  const extra = Object.keys(value).find((property) => !allowed.includes(property));
  if (extra !== undefined) throw validationError(`${location} has unknown property ${extra}`);
  for (const property of ["endpoint", "path"]) {
    if (!Object.hasOwn(value, property)) throw validationError(`${location} is missing property ${property}`);
  }
  return {
    endpoint: requireEnum(value.endpoint, endpoints, `${location}.endpoint`),
    path: requireNonEmptyString(value.path, `${location}.path`),
  };
}

async function normalizeEvidenceList({ value, location, directory, runDirectory, cohortEndpoints }) {
  if (!Array.isArray(value)) throw validationError(`${location} must be an array`);
  const seenPaths = new Set();
  return Promise.all(
    value.map(async (entry, index) => {
      const normalized = validateEvidenceInput(entry, `${location}[${index}]`);
      if (!cohortEndpoints.has(normalized.endpoint)) {
        throw validationError(`${location}[${index}].endpoint is not required for this scenario cell`);
      }
      validateRunRelativePath(normalized.path, directory);
      if (seenPaths.has(normalized.path)) {
        throw validationError(`${location} contains duplicate path ${normalized.path}`);
      }
      seenPaths.add(normalized.path);
      const verified = await stableFileEvidence(runDirectory, normalized.path, directory, false);
      return { ...normalized, sha256: verified.sha256, bytes: verified.bytes };
    }),
  );
}

function validateDisposition(state, value) {
  requireObject(value, "receipt.disposition");
  const specifications = {
    S: ["source-reviewed", ["sourceReference"]],
    O: ["oracle-executed", []],
    R: ["rust-regression", ["regressionReference"]],
    D: ["dual-product", []],
    P: ["product-divergence", ["divergenceReference"]],
    Blocked: ["blocked", ["reason", "unblockAction"]],
    Failed: ["failed", ["reason"]],
  };
  const [kind, fields] = specifications[state];
  requireExactProperties(value, ["kind", ...fields], "receipt.disposition");
  if (value.kind !== kind) {
    throw validationError(`receipt.disposition.kind must be ${kind} for state ${state}`);
  }
  const disposition = { kind };
  for (const field of fields) {
    disposition[field] = requireNonEmptyString(value[field], `receipt.disposition.${field}`);
  }
  return disposition;
}

function validateStateRules({ mode, cell, state, provenance, evidence }, requiredCells) {
  if (state === "D") {
    if (mode !== "formal") {
      throw receiptError("ERR_RECEIPT_STATE", "D evidence requires formal same-run execution");
    }
    if (cell.acceptanceKind !== "dual" || cell.endpoint === "rust-acp") {
      throw receiptError("ERR_RECEIPT_STATE", "D evidence is invalid for product-divergence or ACP cells");
    }
    const legacy = provenance.sources.legacy;
    if (
      legacy.dirty ||
      !legacy.matchesExpectedCommit ||
      legacy.commit !== LEGACY_ORACLE_COMMIT ||
      legacy.expectedCommit !== LEGACY_ORACLE_COMMIT
    ) {
      throw receiptError("ERR_RECEIPT_STATE", "D evidence requires exact clean pinned Legacy provenance");
    }
    if (provenance.sources.rust.dirty) {
      throw receiptError("ERR_RECEIPT_STATE", "D evidence requires clean Rust provenance");
    }
    if (requiredCells !== undefined) {
      const applicableEndpoints = new Set(
        requiredCells
          .filter(
            (required) =>
              required.scenarioId === cell.scenarioId &&
              required.variantId === cell.variantId &&
              required.platform === cell.platform &&
              (required.endpoint === "legacy-node" ||
                (required.endpoint.startsWith("rust-") && required.endpoint !== "rust-acp")),
          )
          .map(({ endpoint }) => endpoint),
      );
      const evidencedEndpoints = new Set(evidence.raw.map(({ endpoint }) => endpoint));
      if (!applicableEndpoints.has("legacy-node")) {
        throw receiptError("ERR_RECEIPT_STATE", "D evidence requires a Legacy cell in the same run shard");
      }
      if (![...applicableEndpoints].some((endpoint) => endpoint.startsWith("rust-"))) {
        throw receiptError(
          "ERR_RECEIPT_STATE",
          "D evidence requires an applicable Rust endpoint in the same run shard",
        );
      }
      for (const endpoint of applicableEndpoints) {
        if (!evidencedEndpoints.has(endpoint)) {
          throw receiptError(
            "ERR_RECEIPT_STATE",
            "D evidence requires run-local raw evidence for every applicable product endpoint",
          );
        }
      }
    }
  }
  if (state === "P" && cell.acceptanceKind !== "product-divergence") {
    throw receiptError("ERR_RECEIPT_STATE", "P evidence requires a product-divergence cell");
  }
}

function receiptPathForCell(cell) {
  const name = [cell.scenarioId, cell.variantId, cell.endpoint, cell.platform]
    .map((value) => encodeURIComponent(value))
    .join("--");
  return `receipts/${name}.json`;
}

function serializeJson(value) {
  return Buffer.from(`${JSON.stringify(value, null, 2)}\n`);
}

function emptyStateCounts() {
  return Object.fromEntries(EVIDENCE_STATES.map((state) => [state, 0]));
}

function identityJson(value) {
  return JSON.stringify(value);
}

function runIdentity(receipt) {
  return {
    runId: receipt.runId,
    mode: receipt.mode,
    platform: receipt.platform,
    manifestSha256: receipt.manifestSha256,
    fixtureHashes: receipt.fixtureHashes,
    driverHashes: receipt.driverHashes,
    provenance: receipt.provenance,
  };
}

async function listReceiptPaths(runDirectory) {
  const root = await ensureRunRoot(runDirectory);
  const receiptsDirectory = join(root, "receipts");
  let status;
  try {
    status = await lstat(receiptsDirectory);
  } catch (error) {
    if (error?.code === "ENOENT") return [];
    throw receiptError("ERR_RECEIPT_COVERAGE", "Receipt directory is unreadable");
  }
  if (status.isSymbolicLink() || !status.isDirectory()) {
    throw receiptError("ERR_RECEIPT_PATH", "Receipt directory must be a real directory");
  }
  const canonical = await realpath(receiptsDirectory);
  if (!isContained(root, canonical)) {
    throw receiptError("ERR_RECEIPT_PATH", "Receipt directory must stay within the current run");
  }
  const entries = await readdir(canonical, { withFileTypes: true });
  const paths = [];
  for (const entry of entries) {
    if (entry.isSymbolicLink() || !entry.isFile() || !entry.name.endsWith(".json")) {
      throw receiptError("ERR_RECEIPT_COVERAGE", "Receipt directory contains an invalid entry");
    }
    paths.push(`receipts/${entry.name}`);
  }
  return paths.sort();
}

async function verifyReceiptEvidence(runDirectory, receipt) {
  for (const [directory, references] of Object.entries(receipt.evidence)) {
    for (const reference of references) {
      const verified = await stableFileEvidence(
        runDirectory,
        reference.path,
        directory,
        false,
      );
      if (verified.sha256 !== reference.sha256 || verified.bytes !== reference.bytes) {
        throw receiptError(
          "ERR_RECEIPT_INTEGRITY",
          "Referenced evidence no longer matches its immutable receipt",
        );
      }
    }
  }
}

function countReceipts(receipts) {
  const byState = emptyStateCounts();
  const groups = new Map();
  for (const receipt of receipts) {
    byState[receipt.state] += 1;
    let group = groups.get(receipt.scenarioGroup);
    if (group === undefined) {
      group = { total: 0, byState: emptyStateCounts() };
      groups.set(receipt.scenarioGroup, group);
    }
    group.total += 1;
    group.byState[receipt.state] += 1;
  }
  return {
    byState,
    byScenarioGroup: Object.fromEntries([...groups.entries()].sort(([left], [right]) => left.localeCompare(right))),
  };
}

function evidenceTypeError() {
  return receiptError(
    "ERR_RECEIPT_EVIDENCE_TYPE",
    "Receipt evidence must contain real directories and regular files only",
  );
}

async function scanRegularFile(path, markerBuffers, chunkSize, counters) {
  let handle;
  try {
    handle = await open(path, constants.O_RDONLY | noFollow);
    const before = await handle.stat({ bigint: true });
    if (!before.isFile()) throw evidenceTypeError();
    counters.filesScanned += 1;
    const maximumMarkerLength = Math.max(...markerBuffers.map(({ bytes }) => bytes.length));
    let carry = Buffer.alloc(0);
    const stream = handle.createReadStream({ autoClose: false, highWaterMark: chunkSize });
    for await (const chunk of stream) {
      counters.bytesScanned += chunk.length;
      const combined = carry.length === 0 ? chunk : Buffer.concat([carry, chunk]);
      if (markerBuffers.some(({ bytes }) => combined.indexOf(bytes) !== -1)) {
        throw new ReceiptSecretError(counters);
      }
      const carryLength = Math.min(maximumMarkerLength - 1, combined.length);
      carry = carryLength === 0 ? Buffer.alloc(0) : Buffer.from(combined.subarray(combined.length - carryLength));
    }
    const after = await handle.stat({ bigint: true });
    const current = await lstat(path, { bigint: true });
    if (!sameFileSnapshot(before, after) || !sameFileSnapshot(after, current)) {
      throw receiptError(
        "ERR_RECEIPT_INTEGRITY",
        "Receipt evidence changed during secret scanning",
      );
    }
  } catch (error) {
    if (error instanceof ReceiptError) throw error;
    throw receiptError("ERR_RECEIPT_EVIDENCE_TYPE", "Receipt evidence could not be scanned safely");
  } finally {
    await handle?.close().catch(() => {});
  }
}

async function walkEvidenceDirectory({ root, path, markerBuffers, chunkSize, counters }) {
  let entries;
  try {
    entries = await readdir(path, { withFileTypes: true });
  } catch {
    throw receiptError("ERR_RECEIPT_EVIDENCE_TYPE", "Receipt evidence could not be scanned safely");
  }
  entries.sort((left, right) => left.name.localeCompare(right.name));
  for (const entry of entries) {
    const candidate = join(path, entry.name);
    let status;
    try {
      status = await lstat(candidate, { bigint: true });
    } catch {
      throw receiptError("ERR_RECEIPT_EVIDENCE_TYPE", "Receipt evidence could not be scanned safely");
    }
    if (status.isSymbolicLink()) throw evidenceTypeError();
    if (status.isDirectory()) {
      let canonical;
      try {
        canonical = await realpath(candidate);
      } catch {
        throw receiptError(
          "ERR_RECEIPT_EVIDENCE_TYPE",
          "Receipt evidence could not be scanned safely",
        );
      }
      if (!isContained(root, canonical)) throw evidenceTypeError();
      await walkEvidenceDirectory({
        root,
        path: canonical,
        markerBuffers,
        chunkSize,
        counters,
      });
      continue;
    }
    if (!status.isFile()) throw evidenceTypeError();
    await scanRegularFile(candidate, markerBuffers, chunkSize, counters);
  }
}

function validatePersistedEvidence(value, location, directory) {
  if (!Array.isArray(value)) throw validationError(`${location} must be an array`);
  return value.map((entry, index) => {
    const entryLocation = `${location}[${index}]`;
    requireObject(entry, entryLocation);
    requireExactProperties(entry, ["endpoint", "path", "sha256", "bytes"], entryLocation);
    const path = requireNonEmptyString(entry.path, `${entryLocation}.path`);
    validateRunRelativePath(path, directory);
    return {
      endpoint: requireEnum(entry.endpoint, endpoints, `${entryLocation}.endpoint`),
      path,
      sha256: requireSha256(entry.sha256, `${entryLocation}.sha256`),
      bytes: requireNonNegativeInteger(entry.bytes, `${entryLocation}.bytes`),
    };
  });
}

function validatePersistedProvenance(value) {
  requireObject(value, "receipt.provenance");
  requireExactProperties(value, ["sources", "artifacts"], "receipt.provenance");
  requireObject(value.sources, "receipt.provenance.sources");
  requireExactProperties(value.sources, ["rust", "legacy"], "receipt.provenance.sources");
  requireObject(value.artifacts, "receipt.provenance.artifacts");
  requireExactProperties(
    value.artifacts,
    ["rustCli", "nodeCli", "nativeBinding"],
    "receipt.provenance.artifacts",
  );
  const normalizePersistedArtifact = (artifact, location) => {
    requireObject(artifact, location);
    requireExactProperties(artifact, ["path", "sha256"], location);
    const path = requireNonEmptyString(artifact.path, `${location}.path`);
    validateRunRelativePath(path);
    return { path, sha256: requireSha256(artifact.sha256, `${location}.sha256`) };
  };
  return {
    sources: {
      rust: normalizeSourceIdentity(value.sources.rust, "receipt.provenance.sources.rust"),
      legacy: normalizeLegacySourceIdentity(
        value.sources.legacy,
        "receipt.provenance.sources.legacy",
      ),
    },
    artifacts: {
      rustCli: normalizePersistedArtifact(
        value.artifacts.rustCli,
        "receipt.provenance.artifacts.rustCli",
      ),
      nodeCli: normalizePersistedArtifact(
        value.artifacts.nodeCli,
        "receipt.provenance.artifacts.nodeCli",
      ),
      nativeBinding: normalizePersistedArtifact(
        value.artifacts.nativeBinding,
        "receipt.provenance.artifacts.nativeBinding",
      ),
    },
  };
}

function validateCellReceiptValue(value) {
  requireObject(value, "receipt");
  requireExactProperties(
    value,
    [
      "schemaVersion",
      "kind",
      "runId",
      "mode",
      "platform",
      "cell",
      "scenarioGroup",
      "manifestSha256",
      "fixtureHashes",
      "driverHashes",
      "provenance",
      "evidence",
      "state",
      "disposition",
    ],
    "receipt",
  );
  if (value.schemaVersion !== 1) throw validationError("receipt.schemaVersion must be 1");
  if (value.kind !== "cell") throw validationError("receipt.kind must be cell");
  const cell = validateRequiredCell(value.cell, "receipt.cell");
  const platform = requireEnum(value.platform, platforms, "receipt.platform");
  if (platform !== cell.platform) throw validationError("receipt.platform must match receipt.cell.platform");
  const scenarioGroup = requireNonEmptyString(value.scenarioGroup, "receipt.scenarioGroup");
  if (!/^C[0-9]{2}$/.test(scenarioGroup) || !cell.scenarioId.startsWith(`${scenarioGroup}-`)) {
    throw validationError("receipt.scenarioGroup must match receipt.cell.scenarioId");
  }
  const state = requireEnum(value.state, evidenceStateSet, "receipt.state");
  const mode = requireEnum(value.mode, modes, "receipt.mode");
  const provenance = validatePersistedProvenance(value.provenance);
  const receipt = {
    schemaVersion: 1,
    kind: "cell",
    runId: requireNonEmptyString(value.runId, "receipt.runId"),
    mode,
    platform,
    cell,
    scenarioGroup,
    manifestSha256: requireSha256(value.manifestSha256, "receipt.manifestSha256"),
    fixtureHashes: normalizeNamedHashes(value.fixtureHashes, "receipt.fixtureHashes"),
    driverHashes: normalizeNamedHashes(value.driverHashes, "receipt.driverHashes"),
    provenance,
    evidence: undefined,
    state,
    disposition: validateDisposition(state, value.disposition),
  };
  requireObject(value.evidence, "receipt.evidence");
  requireExactProperties(value.evidence, ["raw", "semantic"], "receipt.evidence");
  receipt.evidence = {
    raw: validatePersistedEvidence(value.evidence.raw, "receipt.evidence.raw", "raw"),
    semantic: validatePersistedEvidence(
      value.evidence.semantic,
      "receipt.evidence.semantic",
      "semantic",
    ),
  };
  validateStateRules(receipt);
  return receipt;
}

/**
 * Publish immutable raw evidence below a run directory.
 *
 * @param {RawArtifactWriteOptions} options
 * @returns {Promise<{path: string, sha256: string, bytes: number}>}
 */
export async function writeRawArtifact(options) {
  if (options === null || typeof options !== "object" || Array.isArray(options)) {
    throw receiptError("ERR_RECEIPT_INPUT", "writeRawArtifact options must be an object");
  }
  const { runDirectory, path, data } = options;
  const { parent, target } = await resolveCreateTarget(runDirectory, path, "raw");
  return createOnlyAtomic({
    parent,
    target,
    async writeTemporary(handle) {
      const hash = createHash("sha256");
      let bytes = 0;
      for await (const chunk of rawChunks(data)) {
        await writeAll(handle, chunk);
        hash.update(chunk);
        bytes += chunk.length;
        if (!Number.isSafeInteger(bytes)) {
          throw receiptError("ERR_RECEIPT_INPUT", "Raw artifact is too large to index safely");
        }
      }
      return { path, sha256: hash.digest("hex"), bytes };
    },
  });
}

/**
 * Create one immutable cell receipt from a canonical required cell and verified ArtifactSet.
 * Evidence inputs use `{endpoint, path}` and may carry stale hash fields, which are ignored and
 * recomputed from run-local files before publication.
 *
 * @param {CellReceiptWriteOptions} options
 * @returns {Promise<{path: string, sha256: string, bytes: number}>}
 */
export async function writeCellReceipt(options) {
  if (!isPlainObject(options)) {
    throw validationError("writeCellReceipt options must be an object");
  }
  requireExactProperties(
    options,
    ["runDirectory", "requiredCells", "artifacts", "receipt"],
    "writeCellReceipt options",
  );
  const requiredCells = validateRequiredCells(options.requiredCells);
  requireObject(options.receipt, "receipt");
  requireExactProperties(
    options.receipt,
    [
      "runId",
      "mode",
      "cell",
      "scenarioGroup",
      "manifestSha256",
      "fixtureHashes",
      "driverHashes",
      "evidence",
      "state",
      "disposition",
    ],
    "receipt",
  );
  const cell = validateRequiredCell(options.receipt.cell, "receipt.cell");
  const canonicalCell = requiredCells.find((required) => cellKey(required) === cellKey(cell));
  if (canonicalCell === undefined || canonicalCell.acceptanceKind !== cell.acceptanceKind) {
    throw validationError("receipt.cell is not one of the canonical requiredCells");
  }
  const scenarioGroup = requireNonEmptyString(options.receipt.scenarioGroup, "receipt.scenarioGroup");
  if (!/^C[0-9]{2}$/.test(scenarioGroup) || !cell.scenarioId.startsWith(`${scenarioGroup}-`)) {
    throw validationError("receipt.scenarioGroup must match receipt.cell.scenarioId");
  }
  const mode = requireEnum(options.receipt.mode, modes, "receipt.mode");
  const state = requireEnum(options.receipt.state, evidenceStateSet, "receipt.state");
  const provenance = normalizeArtifactSet(options.artifacts);
  const cohortEndpoints = new Set(
    requiredCells
      .filter(
        (required) =>
          required.scenarioId === cell.scenarioId &&
          required.variantId === cell.variantId &&
          required.platform === cell.platform,
      )
      .map(({ endpoint }) => endpoint),
  );
  requireObject(options.receipt.evidence, "receipt.evidence");
  requireExactProperties(options.receipt.evidence, ["raw", "semantic"], "receipt.evidence");
  const [rawEvidence, semanticEvidence] = await Promise.all([
    normalizeEvidenceList({
      value: options.receipt.evidence.raw,
      location: "receipt.evidence.raw",
      directory: "raw",
      runDirectory: options.runDirectory,
      cohortEndpoints,
    }),
    normalizeEvidenceList({
      value: options.receipt.evidence.semantic,
      location: "receipt.evidence.semantic",
      directory: "semantic",
      runDirectory: options.runDirectory,
      cohortEndpoints,
    }),
  ]);
  const persisted = {
    schemaVersion: 1,
    kind: "cell",
    runId: requireNonEmptyString(options.receipt.runId, "receipt.runId"),
    mode,
    platform: cell.platform,
    cell,
    scenarioGroup,
    manifestSha256: requireSha256(
      options.receipt.manifestSha256,
      "receipt.manifestSha256",
    ),
    fixtureHashes: normalizeNamedHashes(options.receipt.fixtureHashes, "receipt.fixtureHashes"),
    driverHashes: normalizeNamedHashes(options.receipt.driverHashes, "receipt.driverHashes"),
    provenance,
    evidence: { raw: rawEvidence, semantic: semanticEvidence },
    state,
    disposition: validateDisposition(state, options.receipt.disposition),
  };
  validateStateRules(persisted, requiredCells);
  const path = receiptPathForCell(cell);
  const bytes = serializeJson(persisted);
  const { parent, target } = await resolveCreateTarget(options.runDirectory, path, "receipts");
  return createOnlyAtomic({
    parent,
    target,
    async writeTemporary(handle) {
      await writeAll(handle, bytes);
      return { path, sha256: createHash("sha256").update(bytes).digest("hex"), bytes: bytes.length };
    },
  });
}

/**
 * Read and validate one closed-shape cell receipt. Evidence bytes are rehashed by finalization.
 *
 * @param {CellReceiptReadOptions} options
 * @returns {Promise<object>}
 */
export async function readCellReceipt(options) {
  if (!isPlainObject(options)) throw validationError("readCellReceipt options must be an object");
  requireExactProperties(options, ["runDirectory", "path"], "readCellReceipt options");
  const path = requireNonEmptyString(options.path, "readCellReceipt options.path");
  validateRunRelativePath(path, "receipts");
  const { contents } = await stableFileEvidence(options.runDirectory, path, "receipts", true);
  let value;
  try {
    value = JSON.parse(contents.toString("utf8"));
  } catch {
    throw validationError("receipt file must contain valid JSON");
  }
  return validateCellReceiptValue(value);
}

/**
 * Finalize one exact same-platform RequiredCell shard. Every receipt and referenced evidence file
 * is freshly hashed before the create-only run index is published.
 *
 * @param {RunIndexFinalizeOptions} options
 * @returns {Promise<object>}
 */
export async function finalizeRunIndex(options) {
  if (!isPlainObject(options)) throw validationError("finalizeRunIndex options must be an object");
  requireExactProperties(options, ["runDirectory", "requiredCells"], "finalizeRunIndex options");
  const requiredCells = validateRequiredCells(options.requiredCells);
  const requiredPlatform = requiredCells[0].platform;
  const receiptPaths = await listReceiptPaths(options.runDirectory);
  const records = [];
  const receiptByCell = new Map();

  for (const path of receiptPaths) {
    const receipt = await readCellReceipt({ runDirectory: options.runDirectory, path });
    if (receipt.platform !== requiredPlatform || receipt.cell.platform !== requiredPlatform) {
      throw receiptError("ERR_RECEIPT_SHARD", "Receipt platforms must match the required platform shard");
    }
    const key = cellKey(receipt.cell);
    if (receiptByCell.has(key)) {
      throw receiptError("ERR_RECEIPT_COVERAGE", "The run contains duplicate cell receipts");
    }
    if (path !== receiptPathForCell(receipt.cell)) {
      throw receiptError("ERR_RECEIPT_COVERAGE", "A receipt filename does not match its canonical cell");
    }
    validateStateRules(receipt, requiredCells);
    await verifyReceiptEvidence(options.runDirectory, receipt);
    const verifiedReceipt = await stableFileEvidence(
      options.runDirectory,
      path,
      "receipts",
      false,
    );
    const record = {
      cell: receipt.cell,
      path,
      sha256: verifiedReceipt.sha256,
      bytes: verifiedReceipt.bytes,
      state: receipt.state,
      scenarioGroup: receipt.scenarioGroup,
    };
    receiptByCell.set(key, { receipt, record });
    records.push({ receipt, record });
  }

  const requiredKeys = new Set(requiredCells.map(cellKey));
  if (receiptByCell.size !== requiredKeys.size) {
    throw receiptError("ERR_RECEIPT_COVERAGE", "Run receipts do not exactly cover the required cells");
  }
  for (const key of requiredKeys) {
    if (!receiptByCell.has(key)) {
      throw receiptError("ERR_RECEIPT_COVERAGE", "Run receipts are missing a required cell");
    }
  }
  for (const key of receiptByCell.keys()) {
    if (!requiredKeys.has(key)) {
      throw receiptError("ERR_RECEIPT_COVERAGE", "Run receipts contain an undeclared extra cell");
    }
  }

  const firstReceipt = records[0]?.receipt;
  if (firstReceipt === undefined) {
    throw receiptError("ERR_RECEIPT_COVERAGE", "Run receipts are missing every required cell");
  }
  const expectedIdentity = identityJson(runIdentity(firstReceipt));
  for (const { receipt } of records.slice(1)) {
    if (identityJson(runIdentity(receipt)) !== expectedIdentity) {
      throw receiptError(
        "ERR_RECEIPT_MIXED_IDENTITY",
        "Run receipts contain mixed execution identities",
      );
    }
  }

  const ordered = requiredCells.map((cell) => receiptByCell.get(cellKey(cell)));
  const orderedReceipts = ordered.map(({ receipt }) => receipt);
  const identity = runIdentity(firstReceipt);
  const index = {
    schemaVersion: 1,
    kind: "run-index",
    ...identity,
    receipts: ordered.map(({ record }) => record),
    counts: countReceipts(orderedReceipts),
  };
  const bytes = serializeJson(index);
  const { parent, target } = await resolveCreateTarget(options.runDirectory, "index.json");
  return createOnlyAtomic({
    parent,
    target,
    async writeTemporary(handle) {
      await writeAll(handle, bytes);
      return index;
    },
  });
}

/**
 * Stream every regular file below `raw/` and `semantic/` with bounded chunk memory. A finding
 * throws ReceiptSecretError containing safe counts only.
 *
 * @param {SecretScanOptions} options
 * @returns {Promise<{filesScanned: number, bytesScanned: number, markersScanned: number}>}
 */
export async function scanReceiptSecrets(options) {
  if (!isPlainObject(options)) throw validationError("scanReceiptSecrets options must be an object");
  const allowed = new Set(["runDirectory", "markers", "chunkSize"]);
  const extra = Object.keys(options).find((property) => !allowed.has(property));
  if (extra !== undefined) {
    throw validationError(`scanReceiptSecrets options has unknown property ${extra}`);
  }
  for (const property of ["runDirectory", "markers"]) {
    if (!Object.hasOwn(options, property)) {
      throw validationError(`scanReceiptSecrets options is missing property ${property}`);
    }
  }
  requireNonEmptyString(options.runDirectory, "scanReceiptSecrets options.runDirectory");
  if (!Array.isArray(options.markers) || options.markers.length === 0) {
    throw validationError("scanReceiptSecrets options.markers must be a non-empty array");
  }
  const markerBuffers = options.markers.map((marker, index) => {
    if (typeof marker !== "string" || marker.length === 0) {
      throw validationError(`scanReceiptSecrets options.markers[${index}] must be non-empty`);
    }
    const bytes = Buffer.from(marker);
    if (bytes.length === 0) {
      throw validationError(`scanReceiptSecrets options.markers[${index}] must be non-empty`);
    }
    return { bytes };
  });
  const chunkSize = options.chunkSize ?? 64 * 1024;
  if (!Number.isSafeInteger(chunkSize) || chunkSize < 1 || chunkSize > 1024 * 1024) {
    throw validationError("scanReceiptSecrets options.chunkSize must be between 1 and 1048576");
  }
  const root = await ensureRunRoot(options.runDirectory);
  const counters = {
    filesScanned: 0,
    bytesScanned: 0,
    markersScanned: markerBuffers.length,
  };
  for (const directory of ["raw", "semantic"]) {
    const candidate = join(root, directory);
    let status;
    try {
      status = await lstat(candidate);
    } catch (error) {
      if (error?.code === "ENOENT") continue;
      throw receiptError("ERR_RECEIPT_EVIDENCE_TYPE", "Receipt evidence could not be scanned safely");
    }
    if (status.isSymbolicLink() || !status.isDirectory()) throw evidenceTypeError();
    let canonical;
    try {
      canonical = await realpath(candidate);
    } catch {
      throw receiptError(
        "ERR_RECEIPT_EVIDENCE_TYPE",
        "Receipt evidence could not be scanned safely",
      );
    }
    if (!isContained(root, canonical)) throw evidenceTypeError();
    await walkEvidenceDirectory({
      root,
      path: canonical,
      markerBuffers,
      chunkSize,
      counters,
    });
  }
  return counters;
}
