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
const evidenceDirectories = new Set(["raw", "semantic"]);
const scenarioGroups = new Set([
  "C01", "C02", "C03", "C04", "C05", "C06",
  "C07", "C08", "C09", "C10", "C11", "C12",
]);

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
 * @property {string} kind Portable artifact-kind token unique per endpoint.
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
 * @typedef {{runDirectory: string, requiredCells: RequiredCell[], artifacts: ArtifactSet}} RunIndexFinalizeOptions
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

function requireEvidenceKind(value, location) {
  if (typeof value !== "string" || !/^[a-z][a-z0-9]*(?:[._-][a-z0-9]+)*$/.test(value)) {
    throw validationError(`${location} must be a portable evidence-kind token`);
  }
  return value;
}

function compareCodeUnits(left, right) {
  if (left < right) return -1;
  if (left > right) return 1;
  return 0;
}

function isContained(root, candidate) {
  const child = relative(root, candidate);
  return child === "" || (!isAbsolute(child) && child !== ".." && !child.startsWith(`..${sep}`));
}

function validatePortablePathSegment(segment) {
  if (
    /[\u0000-\u001f\u007f<>:"|?*]/u.test(segment) ||
    /[. ]$/u.test(segment)
  ) {
    throw receiptError("ERR_RECEIPT_PATH", "Stored paths must use Windows-portable segments");
  }
  const deviceBase = segment.split(".", 1)[0].toUpperCase();
  if (
    /^(?:CON|PRN|AUX|NUL|CONIN\$|CONOUT\$|CLOCK\$|COM[1-9¹²³]|LPT[1-9¹²³])$/u.test(
      deviceBase,
    )
  ) {
    throw receiptError("ERR_RECEIPT_PATH", "Stored paths must not use Windows device aliases");
  }
}

function validateRunRelativePath(value, expectedDirectory) {
  if (typeof value !== "string" || value.length === 0 || /[\u0000-\u001f\u007f]/u.test(value)) {
    throw receiptError("ERR_RECEIPT_PATH", "Evidence path must be a non-empty run-relative path");
  }
  if (
    value.includes("\\") ||
    /^[A-Za-z]:/u.test(value) ||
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
  for (const segment of segments) validatePortablePathSegment(segment);
  if (
    expectedDirectory !== undefined &&
    (segments[0] !== expectedDirectory || segments.length < 2)
  ) {
    throw receiptError(
      "ERR_RECEIPT_PATH",
      `Evidence path must be stored under ${expectedDirectory}/`,
    );
  }
  return segments;
}

function requireRepositoryReference(value, location) {
  requireNonEmptyString(value, location);
  const parts = value.split("#");
  if (parts.length > 2) {
    throw receiptError("ERR_RECEIPT_PATH", `${location} must contain at most one safe fragment`);
  }
  validateRunRelativePath(parts[0]);
  if (parts.length === 2) {
    const fragmentSegments = parts[1].split("/");
    if (
      fragmentSegments.some(
        (segment) => !/^[A-Za-z0-9][A-Za-z0-9._~-]*$/u.test(segment),
      )
    ) {
      throw receiptError("ERR_RECEIPT_PATH", `${location} contains an unsafe fragment`);
    }
  }
  return value;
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

async function resolveCreateTarget(runDirectory, relativePath, expectedDirectory, expectedRoot) {
  const segments = validateRunRelativePath(relativePath, expectedDirectory);
  const root = await ensureRunRoot(runDirectory);
  let rootIdentity;
  if (expectedRoot === undefined) {
    rootIdentity = await captureDirectoryIdentity(
      root,
      "runDirectory must remain a real directory",
    );
  } else {
    await requireExistingRoot(expectedRoot);
    if (root !== expectedRoot.path) {
      throw receiptError("ERR_RECEIPT_PATH", "Run directory changed during publication");
    }
    rootIdentity = expectedRoot.identity;
  }
  let parent = root;
  for (const segment of segments.slice(0, -1)) {
    parent = await ensureRealDirectory(parent, segment, root);
  }
  const parentIdentity = await captureDirectoryIdentity(
    parent,
    "Evidence parent must remain a real directory",
  );
  return {
    root,
    rootIdentity,
    parent,
    parentIdentity,
    target: join(parent, segments.at(-1)),
  };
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

async function captureDirectoryIdentity(path, message) {
  let status;
  let canonical;
  try {
    status = await lstat(path, { bigint: true });
    canonical = await realpath(path);
  } catch {
    throw receiptError("ERR_RECEIPT_PATH", message);
  }
  if (status.isSymbolicLink() || !status.isDirectory() || canonical !== path) {
    throw receiptError("ERR_RECEIPT_PATH", message);
  }
  const canonicalStatus = await lstat(canonical, { bigint: true });
  if (!sameIdentity(status, canonicalStatus)) {
    throw receiptError("ERR_RECEIPT_PATH", message);
  }
  return canonicalStatus;
}

async function requireDirectoryIdentity(path, identity, message) {
  const current = await captureDirectoryIdentity(path, message);
  if (!sameIdentity(current, identity)) {
    throw receiptError("ERR_RECEIPT_PATH", message);
  }
}

async function removeOwnedPath(path, identity) {
  try {
    const current = await lstat(path, { bigint: true });
    if (sameIdentity(current, identity)) await unlink(path);
  } catch (error) {
    if (error?.code !== "ENOENT") throw error;
  }
}

async function createOnlyAtomic({
  root,
  rootIdentity,
  parent,
  parentIdentity,
  target,
  writeTemporary,
}) {
  const lockPath = `${target}.lock`;
  let lockHandle;
  let lockIdentity;
  let temporaryPath;
  let temporaryHandle;
  let temporaryIdentity;
  let temporarySnapshot;
  let published = false;

  try {
    await requireDirectoryIdentity(root, rootIdentity, "Run directory changed during publication");
    await requireDirectoryIdentity(
      parent,
      parentIdentity,
      "Evidence parent changed during publication",
    );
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
    await requireDirectoryIdentity(root, rootIdentity, "Run directory changed during publication");
    await requireDirectoryIdentity(
      parent,
      parentIdentity,
      "Evidence parent changed during publication",
    );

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
    temporaryIdentity = await temporaryHandle.stat({ bigint: true });
    const result = await writeTemporary(temporaryHandle);
    await temporaryHandle.sync();
    temporarySnapshot = await temporaryHandle.stat({ bigint: true });
    await temporaryHandle.close();
    temporaryHandle = undefined;

    await requireDirectoryIdentity(root, rootIdentity, "Run directory changed during publication");
    await requireDirectoryIdentity(
      parent,
      parentIdentity,
      "Evidence parent changed during publication",
    );
    if (await pathExists(target)) {
      throw receiptError("ERR_RECEIPT_EXISTS", "The requested immutable artifact already exists");
    }
    const currentTemporary = await lstat(temporaryPath, { bigint: true });
    if (!sameFileSnapshot(currentTemporary, temporarySnapshot)) {
      throw receiptError("ERR_RECEIPT_INTEGRITY", "Temporary artifact changed during publication");
    }
    await rename(temporaryPath, target);
    published = true;
    await requireDirectoryIdentity(root, rootIdentity, "Run directory changed during publication");
    await requireDirectoryIdentity(
      parent,
      parentIdentity,
      "Evidence parent changed during publication",
    );
    await syncDirectory(parent);
    return result;
  } finally {
    await temporaryHandle?.close().catch(() => {});
    let stableDirectories = false;
    try {
      await requireDirectoryIdentity(root, rootIdentity, "Run directory changed during cleanup");
      await requireDirectoryIdentity(parent, parentIdentity, "Evidence parent changed during cleanup");
      stableDirectories = true;
    } catch {}
    if (
      stableDirectories &&
      !published &&
      temporaryPath !== undefined &&
      temporaryIdentity !== undefined
    ) {
      await removeOwnedPath(temporaryPath, temporaryIdentity);
    }
    await lockHandle?.close().catch(() => {});
    if (stableDirectories && lockIdentity !== undefined) {
      await removeOwnedPath(lockPath, lockIdentity);
    }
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
  return hashes.sort((left, right) => compareCodeUnits(left.name, right.name));
}

async function verifyNamedHashes(value, location, repositoryRoot) {
  const normalized = normalizeNamedHashes(value, location);
  return Promise.all(
    normalized.map(async (entry) => {
      const verified = await stableFileFromRoot(repositoryRoot, entry.name, false);
      if (verified.sha256 !== entry.sha256) {
        throw receiptError(
          "ERR_RECEIPT_INTEGRITY",
          "A named source file does not match its supplied SHA-256 digest",
        );
      }
      return { name: entry.name, sha256: verified.sha256 };
    }),
  );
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

async function normalizeArtifact(value, sourceRoot, sourceRootPath, location) {
  requireObject(value, location);
  requireExactProperties(value, ["path", "sha256"], location);
  const path = relativeProductPath(sourceRootPath, value.path, location);
  const expectedSha256 = requireSha256(value.sha256, `${location}.sha256`);
  const verified = await stableFileFromRoot(sourceRoot, path, false);
  if (verified.sha256 !== expectedSha256) {
    throw receiptError(
      "ERR_RECEIPT_INTEGRITY",
      "A product artifact does not match its supplied SHA-256 digest",
    );
  }
  return { path, sha256: verified.sha256 };
}

async function normalizeArtifactSet(value) {
  requireObject(value, "artifacts");
  requireExactProperties(
    value,
    ["repositoryRoot", "legacyDir", "rustCli", "nodeCli", "nativeBinding", "rust", "legacy"],
    "artifacts",
  );
  const repositoryRoot = requireNonEmptyString(value.repositoryRoot, "artifacts.repositoryRoot");
  const legacyDir = requireNonEmptyString(value.legacyDir, "artifacts.legacyDir");
  const repository = await captureExistingRoot(repositoryRoot, "artifacts.repositoryRoot");
  await captureExistingRoot(legacyDir, "artifacts.legacyDir");
  const nodeSourceRootPath = join(repositoryRoot, "packages", "pi");
  const nodeSourceRoot = await captureExistingRoot(
    nodeSourceRootPath,
    "artifacts.nodeCli.sourceRoot",
  );
  const [rustCli, nodeCli, nativeBinding] = await Promise.all([
    normalizeArtifact(value.rustCli, repository, repositoryRoot, "artifacts.rustCli"),
    normalizeArtifact(value.nodeCli, nodeSourceRoot, nodeSourceRootPath, "artifacts.nodeCli"),
    normalizeArtifact(
      value.nativeBinding,
      repository,
      repositoryRoot,
      "artifacts.nativeBinding",
    ),
  ]);
  return {
    persisted: {
      sources: {
        rust: normalizeSourceIdentity(value.rust, "artifacts.rust"),
        legacy: normalizeLegacySourceIdentity(value.legacy, "artifacts.legacy"),
      },
      artifacts: { rustCli, nodeCli, nativeBinding },
    },
    repositoryRoot: repository,
  };
}

async function captureExistingRoot(path, location) {
  if (!isAbsolute(path)) throw validationError(`${location} must be an absolute directory path`);
  let status;
  let canonical;
  try {
    status = await lstat(path, { bigint: true });
    canonical = await realpath(path);
  } catch {
    throw receiptError("ERR_RECEIPT_INTEGRITY", "A verified source root is missing or unreadable");
  }
  if (status.isSymbolicLink() || !status.isDirectory()) {
    throw receiptError("ERR_RECEIPT_PATH", "Verified source roots must be real directories");
  }
  const canonicalStatus = await lstat(canonical, { bigint: true });
  if (!sameIdentity(status, canonicalStatus)) {
    throw receiptError("ERR_RECEIPT_INTEGRITY", "A verified source root changed during verification");
  }
  return { requestedPath: path, path: canonical, identity: canonicalStatus };
}

async function requireExistingRoot(root) {
  let status;
  let canonical;
  try {
    status = await lstat(root.requestedPath, { bigint: true });
    canonical = await realpath(root.requestedPath);
  } catch {
    throw receiptError("ERR_RECEIPT_INTEGRITY", "A verified source root changed during verification");
  }
  if (
    status.isSymbolicLink() ||
    !status.isDirectory() ||
    canonical !== root.path ||
    !sameIdentity(status, root.identity)
  ) {
    throw receiptError("ERR_RECEIPT_INTEGRITY", "A verified source root changed during verification");
  }
}

async function stableFileFromRoot(root, relativePath, collectBytes) {
  const segments = validateRunRelativePath(relativePath);
  await requireExistingRoot(root);
  let parent = root.path;
  const parents = [];
  for (const segment of segments.slice(0, -1)) {
    const candidate = join(parent, segment);
    let status;
    let canonical;
    try {
      status = await lstat(candidate, { bigint: true });
      canonical = await realpath(candidate);
    } catch {
      throw receiptError("ERR_RECEIPT_INTEGRITY", "A referenced source file is missing or unreadable");
    }
    if (status.isSymbolicLink()) {
      throw receiptError("ERR_RECEIPT_PATH", "Referenced files may not traverse symbolic links");
    }
    if (!status.isDirectory() || !isContained(root.path, canonical)) {
      throw receiptError("ERR_RECEIPT_INTEGRITY", "A referenced source path is not a real directory");
    }
    const canonicalStatus = await lstat(canonical, { bigint: true });
    if (!sameIdentity(status, canonicalStatus)) {
      throw receiptError("ERR_RECEIPT_INTEGRITY", "A referenced source path changed during verification");
    }
    parents.push({ path: canonical, identity: canonicalStatus });
    parent = canonical;
  }

  const path = join(parent, segments.at(-1));
  let pathStatus;
  let canonicalPath;
  try {
    pathStatus = await lstat(path, { bigint: true });
    canonicalPath = await realpath(path);
  } catch {
    throw receiptError("ERR_RECEIPT_INTEGRITY", "A referenced source file is missing or unreadable");
  }
  if (pathStatus.isSymbolicLink()) {
    throw receiptError("ERR_RECEIPT_PATH", "Referenced files must not be symbolic links");
  }
  if (!pathStatus.isFile() || !isContained(root.path, canonicalPath)) {
    throw receiptError("ERR_RECEIPT_INTEGRITY", "A referenced source file must be a regular file");
  }

  let handle;
  try {
    handle = await open(canonicalPath, constants.O_RDONLY | noFollow);
    const before = await handle.stat({ bigint: true });
    if (!before.isFile() || !sameFileSnapshot(before, pathStatus)) {
      throw receiptError("ERR_RECEIPT_INTEGRITY", "A referenced source file changed during verification");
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
    const current = await lstat(path, { bigint: true });
    await requireExistingRoot(root);
    for (const directory of parents) {
      await requireDirectoryIdentity(
        directory.path,
        directory.identity,
        "A referenced source directory changed during verification",
      );
    }
    if (!sameFileSnapshot(before, after) || !sameFileSnapshot(after, current)) {
      throw receiptError("ERR_RECEIPT_INTEGRITY", "A referenced source file changed during verification");
    }
    const bytes = Number(after.size);
    if (!Number.isSafeInteger(bytes)) {
      throw receiptError("ERR_RECEIPT_INTEGRITY", "A referenced source file is too large to index safely");
    }
    return {
      sha256: hash.digest("hex"),
      bytes,
      contents,
      identity: `${after.dev}:${after.ino}`,
    };
  } finally {
    await handle?.close();
  }
}

async function captureRunRoot(runDirectory) {
  const root = await ensureRunRoot(runDirectory);
  return captureExistingRoot(root, "runDirectory");
}

async function stableFileEvidence(
  runDirectory,
  relativePath,
  expectedDirectory,
  collectBytes,
  runRoot,
) {
  validateRunRelativePath(relativePath, expectedDirectory);
  const root = runRoot ?? await captureRunRoot(runDirectory);
  return stableFileFromRoot(root, relativePath, collectBytes);
}

function validateEvidenceInput(value, location) {
  requireObject(value, location);
  const allowed = ["endpoint", "kind", "path", "sha256", "bytes"];
  const extra = Object.keys(value).find((property) => !allowed.includes(property));
  if (extra !== undefined) throw validationError(`${location} has unknown property ${extra}`);
  for (const property of ["endpoint", "kind", "path"]) {
    if (!Object.hasOwn(value, property)) throw validationError(`${location} is missing property ${property}`);
  }
  return {
    endpoint: requireEnum(value.endpoint, endpoints, `${location}.endpoint`),
    kind: requireEvidenceKind(value.kind, `${location}.kind`),
    path: requireNonEmptyString(value.path, `${location}.path`),
  };
}

async function normalizeEvidenceList({
  value,
  location,
  directory,
  runDirectory,
  runRoot,
  cohortEndpoints,
}) {
  if (!Array.isArray(value)) throw validationError(`${location} must be an array`);
  return Promise.all(
    value.map(async (entry, index) => {
      const normalized = validateEvidenceInput(entry, `${location}[${index}]`);
      if (!cohortEndpoints.has(normalized.endpoint)) {
        throw validationError(`${location}[${index}].endpoint is not required for this scenario cell`);
      }
      validateRunRelativePath(normalized.path, directory);
      const verified = await stableFileEvidence(
        runDirectory,
        normalized.path,
        directory,
        false,
        runRoot,
      );
      return {
        reference: { ...normalized, sha256: verified.sha256, bytes: verified.bytes },
        identity: verified.identity,
        layer: directory,
      };
    }),
  );
}

function validateEvidenceClaims(entries, location = "receipt.evidence") {
  const paths = new Set();
  const endpointKinds = new Set();
  const identities = new Set();
  for (const entry of entries) {
    const reference = entry.reference ?? entry;
    if (paths.has(reference.path)) {
      throw validationError(`${location} contains duplicate path ${reference.path}`);
    }
    paths.add(reference.path);
    const endpointKind = `${reference.endpoint}\0${reference.kind}`;
    if (endpointKinds.has(endpointKind)) {
      throw validationError(
        `${location} contains duplicate endpoint and kind ${reference.endpoint}/${reference.kind}`,
      );
    }
    endpointKinds.add(endpointKind);
    if (entry.identity !== undefined) {
      if (identities.has(entry.identity)) {
        throw receiptError(
          "ERR_RECEIPT_INTEGRITY",
          "One evidence file identity cannot represent multiple receipt claims",
        );
      }
      identities.add(entry.identity);
    }
  }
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
    const location = `receipt.disposition.${field}`;
    disposition[field] = field.endsWith("Reference")
      ? requireRepositoryReference(value[field], location)
      : requireNonEmptyString(value[field], location);
  }
  return disposition;
}

function validateStateRules({ mode, cell, state, provenance, evidence }, requiredCells) {
  const legacy = provenance.sources.legacy;
  const hasExactLegacyProvenance =
    !legacy.dirty &&
    legacy.matchesExpectedCommit &&
    legacy.commit === LEGACY_ORACLE_COMMIT &&
    legacy.expectedCommit === LEGACY_ORACLE_COMMIT;
  const rawEndpoints = new Set(evidence.raw.map(({ endpoint }) => endpoint));

  if (state === "O") {
    if (mode !== "capture" || cell.endpoint !== "legacy-node") {
      throw receiptError("ERR_RECEIPT_STATE", "O evidence is capture evidence for Legacy only");
    }
    if (!hasExactLegacyProvenance) {
      throw receiptError("ERR_RECEIPT_STATE", "O evidence requires exact clean pinned Legacy provenance");
    }
    if (!rawEndpoints.has("legacy-node")) {
      throw receiptError("ERR_RECEIPT_STATE", "O evidence requires current-run Legacy raw evidence");
    }
  }

  if (state === "R" && cell.endpoint === "legacy-node") {
    throw receiptError("ERR_RECEIPT_STATE", "R evidence must target an owning Rust regression");
  }

  if (state === "D") {
    if (mode !== "formal") {
      throw receiptError("ERR_RECEIPT_STATE", "D evidence requires formal same-run execution");
    }
    if (cell.acceptanceKind !== "dual" || cell.endpoint === "rust-acp") {
      throw receiptError("ERR_RECEIPT_STATE", "D evidence is invalid for product-divergence or ACP cells");
    }
    if (!hasExactLegacyProvenance) {
      throw receiptError("ERR_RECEIPT_STATE", "D evidence requires exact clean pinned Legacy provenance");
    }
    if (provenance.sources.rust.dirty) {
      throw receiptError("ERR_RECEIPT_STATE", "D evidence requires clean Rust provenance");
    }
    if (
      !rawEndpoints.has("legacy-node") ||
      !["rust-standalone", "rust-node"].some((endpoint) => rawEndpoints.has(endpoint))
    ) {
      throw receiptError(
        "ERR_RECEIPT_STATE",
        "D evidence requires run-local Legacy and non-ACP Rust raw evidence",
      );
    }
    if (requiredCells !== undefined) {
      const applicableEndpoints = new Set(
        requiredCells
          .filter(
            (required) =>
              required.scenarioId === cell.scenarioId &&
              required.variantId === cell.variantId &&
              required.platform === cell.platform &&
              required.acceptanceKind === "dual" &&
              (required.endpoint === "legacy-node" ||
                (required.endpoint.startsWith("rust-") && required.endpoint !== "rust-acp")),
          )
          .map(({ endpoint }) => endpoint),
      );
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
        if (!rawEndpoints.has(endpoint)) {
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

  if (state === "Failed") {
    if (cell.acceptanceKind === "product-divergence") {
      if (!rawEndpoints.has(cell.endpoint)) {
        throw receiptError(
          "ERR_RECEIPT_STATE",
          "Failed product-divergence evidence requires current-run raw evidence for that product",
        );
      }
      return;
    }
    if (!rawEndpoints.has("legacy-node")) {
      throw receiptError(
        "ERR_RECEIPT_STATE",
        "Failed dual evidence requires current-run Legacy raw evidence",
      );
    }
    if (cell.endpoint !== "legacy-node") {
      if (!rawEndpoints.has(cell.endpoint)) {
        throw receiptError(
          "ERR_RECEIPT_STATE",
          "Failed dual evidence requires raw evidence for the compared Rust endpoint",
        );
      }
      return;
    }
    const applicableRustEndpoints = requiredCells === undefined
      ? new Set(["rust-standalone", "rust-node"])
      : new Set(
          requiredCells
            .filter(
              (required) =>
                required.scenarioId === cell.scenarioId &&
                required.variantId === cell.variantId &&
                required.platform === cell.platform &&
                required.endpoint.startsWith("rust-") &&
                required.endpoint !== "rust-acp",
            )
            .map(({ endpoint }) => endpoint),
        );
    if (![...applicableRustEndpoints].some((endpoint) => rawEndpoints.has(endpoint))) {
      throw receiptError(
        "ERR_RECEIPT_STATE",
        "Failed Legacy evidence requires raw evidence for an applicable Rust endpoint",
      );
    }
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

async function listReceiptPaths(runDirectory, runRoot) {
  const rootContext = runRoot ?? await captureRunRoot(runDirectory);
  await requireExistingRoot(rootContext);
  const root = rootContext.path;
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
  const directoryIdentity = await captureDirectoryIdentity(
    canonical,
    "Receipt directory changed during finalization",
  );
  const entries = await readdir(canonical, { withFileTypes: true });
  const paths = [];
  for (const entry of entries) {
    if (entry.isSymbolicLink() || !entry.isFile() || !entry.name.endsWith(".json")) {
      throw receiptError("ERR_RECEIPT_COVERAGE", "Receipt directory contains an invalid entry");
    }
    paths.push(`receipts/${entry.name}`);
  }
  await requireExistingRoot(rootContext);
  await requireDirectoryIdentity(
    canonical,
    directoryIdentity,
    "Receipt directory changed during finalization",
  );
  return paths.sort(compareCodeUnits);
}

async function verifyReceiptEvidence(runDirectory, receipt, runRoot) {
  const verifiedEntries = [];
  for (const [directory, references] of Object.entries(receipt.evidence)) {
    for (const reference of references) {
      const verified = await stableFileEvidence(
        runDirectory,
        reference.path,
        directory,
        false,
        runRoot,
      );
      if (verified.sha256 !== reference.sha256 || verified.bytes !== reference.bytes) {
        throw receiptError(
          "ERR_RECEIPT_INTEGRITY",
          "Referenced evidence no longer matches its immutable receipt",
        );
      }
      verifiedEntries.push({ reference, identity: verified.identity, layer: directory });
    }
  }
  validateEvidenceClaims(verifiedEntries);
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
    byScenarioGroup: Object.fromEntries(
      [...groups.entries()].sort(([left], [right]) => compareCodeUnits(left, right)),
    ),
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

async function walkEvidenceDirectory({ runRoot, root, path, markerBuffers, chunkSize, counters }) {
  const directoryIdentity = await captureDirectoryIdentity(
    path,
    "Receipt evidence directory changed during secret scanning",
  );
  let entries;
  try {
    entries = await readdir(path, { withFileTypes: true });
  } catch {
    throw receiptError("ERR_RECEIPT_EVIDENCE_TYPE", "Receipt evidence could not be scanned safely");
  }
  entries.sort((left, right) => compareCodeUnits(left.name, right.name));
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
        runRoot,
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
  await requireExistingRoot(runRoot);
  await requireDirectoryIdentity(
    path,
    directoryIdentity,
    "Receipt evidence directory changed during secret scanning",
  );
}

function validatePersistedEvidence(value, location, directory) {
  if (!Array.isArray(value)) throw validationError(`${location} must be an array`);
  return value.map((entry, index) => {
    const entryLocation = `${location}[${index}]`;
    requireObject(entry, entryLocation);
    requireExactProperties(entry, ["endpoint", "kind", "path", "sha256", "bytes"], entryLocation);
    const path = requireNonEmptyString(entry.path, `${entryLocation}.path`);
    validateRunRelativePath(path, directory);
    return {
      endpoint: requireEnum(entry.endpoint, endpoints, `${entryLocation}.endpoint`),
      kind: requireEvidenceKind(entry.kind, `${entryLocation}.kind`),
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
  const scenarioGroup = requireEnum(value.scenarioGroup, scenarioGroups, "receipt.scenarioGroup");
  if (!cell.scenarioId.startsWith(`${scenarioGroup}-`)) {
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
  validateEvidenceClaims([...receipt.evidence.raw, ...receipt.evidence.semantic]);
  validateStateRules(receipt);
  return receipt;
}

/**
 * Publish immutable raw or semantic evidence below a run directory. A crash-left sibling lock
 * fails closed. Continue with a fresh run ID and directory instead of deleting the abandoned lock.
 *
 * @param {RawArtifactWriteOptions} options
 * @returns {Promise<{path: string, sha256: string, bytes: number}>}
 */
export async function writeRawArtifact(options) {
  if (options === null || typeof options !== "object" || Array.isArray(options)) {
    throw receiptError("ERR_RECEIPT_INPUT", "writeRawArtifact options must be an object");
  }
  const { runDirectory, path, data } = options;
  const evidenceDirectory = typeof path === "string" ? path.split("/", 1)[0] : undefined;
  if (!evidenceDirectories.has(evidenceDirectory)) {
    throw receiptError(
      "ERR_RECEIPT_PATH",
      "Evidence path must be stored under raw/ or semantic/",
    );
  }
  const targetContext = await resolveCreateTarget(runDirectory, path, evidenceDirectory);
  return createOnlyAtomic({
    ...targetContext,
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
 * Evidence inputs use `{endpoint, kind, path}` and may carry stale hash fields, which are ignored
 * and recomputed from run-local files before publication. Product, fixture, and driver hashes are
 * also freshly verified from the runtime-only source roots.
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
  const scenarioGroup = requireEnum(
    options.receipt.scenarioGroup,
    scenarioGroups,
    "receipt.scenarioGroup",
  );
  if (!cell.scenarioId.startsWith(`${scenarioGroup}-`)) {
    throw validationError("receipt.scenarioGroup must match receipt.cell.scenarioId");
  }
  const mode = requireEnum(options.receipt.mode, modes, "receipt.mode");
  const state = requireEnum(options.receipt.state, evidenceStateSet, "receipt.state");
  const runRoot = await captureRunRoot(options.runDirectory);
  const verifiedArtifacts = await normalizeArtifactSet(options.artifacts);
  const provenance = verifiedArtifacts.persisted;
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
  const [rawEvidenceEntries, semanticEvidenceEntries, fixtureHashes, driverHashes] = await Promise.all([
    normalizeEvidenceList({
      value: options.receipt.evidence.raw,
      location: "receipt.evidence.raw",
      directory: "raw",
      runDirectory: options.runDirectory,
      runRoot,
      cohortEndpoints,
    }),
    normalizeEvidenceList({
      value: options.receipt.evidence.semantic,
      location: "receipt.evidence.semantic",
      directory: "semantic",
      runDirectory: options.runDirectory,
      runRoot,
      cohortEndpoints,
    }),
    verifyNamedHashes(
      options.receipt.fixtureHashes,
      "receipt.fixtureHashes",
      verifiedArtifacts.repositoryRoot,
    ),
    verifyNamedHashes(
      options.receipt.driverHashes,
      "receipt.driverHashes",
      verifiedArtifacts.repositoryRoot,
    ),
  ]);
  validateEvidenceClaims([...rawEvidenceEntries, ...semanticEvidenceEntries]);
  const rawEvidence = rawEvidenceEntries.map(({ reference }) => reference);
  const semanticEvidence = semanticEvidenceEntries.map(({ reference }) => reference);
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
    fixtureHashes,
    driverHashes,
    provenance,
    evidence: { raw: rawEvidence, semantic: semanticEvidence },
    state,
    disposition: validateDisposition(state, options.receipt.disposition),
  };
  validateStateRules(persisted, requiredCells);
  const path = receiptPathForCell(cell);
  const bytes = serializeJson(persisted);
  const targetContext = await resolveCreateTarget(
    options.runDirectory,
    path,
    "receipts",
    runRoot,
  );
  return createOnlyAtomic({
    ...targetContext,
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
  const runRoot = await captureRunRoot(options.runDirectory);
  return (await readCellReceiptSnapshot(options, runRoot)).receipt;
}

async function readCellReceiptSnapshot(options, runRoot) {
  const path = requireNonEmptyString(options.path, "readCellReceipt options.path");
  validateRunRelativePath(path, "receipts");
  const file = await stableFileEvidence(
    options.runDirectory,
    path,
    "receipts",
    true,
    runRoot,
  );
  let value;
  try {
    value = JSON.parse(file.contents.toString("utf8"));
  } catch {
    throw validationError("receipt file must contain valid JSON");
  }
  return { receipt: validateCellReceiptValue(value), file };
}

/**
 * Finalize one exact same-platform RequiredCell shard against the current ArtifactSet. Every
 * product, named source file, receipt, and referenced evidence file is freshly hashed before the
 * create-only run index is published.
 *
 * @param {RunIndexFinalizeOptions} options
 * @returns {Promise<object>}
 */
export async function finalizeRunIndex(options) {
  if (!isPlainObject(options)) throw validationError("finalizeRunIndex options must be an object");
  requireExactProperties(
    options,
    ["runDirectory", "requiredCells", "artifacts"],
    "finalizeRunIndex options",
  );
  const requiredCells = validateRequiredCells(options.requiredCells);
  const runRoot = await captureRunRoot(options.runDirectory);
  const currentArtifacts = await normalizeArtifactSet(options.artifacts);
  const requiredPlatform = requiredCells[0].platform;
  const requiredByCell = new Map(requiredCells.map((cell) => [cellKey(cell), cell]));
  const receiptPaths = await listReceiptPaths(options.runDirectory, runRoot);
  const records = [];
  const receiptByCell = new Map();

  for (const path of receiptPaths) {
    const { receipt, file: verifiedReceipt } = await readCellReceiptSnapshot(
      { runDirectory: options.runDirectory, path },
      runRoot,
    );
    if (receipt.platform !== requiredPlatform || receipt.cell.platform !== requiredPlatform) {
      throw receiptError("ERR_RECEIPT_SHARD", "Receipt platforms must match the required platform shard");
    }
    const key = cellKey(receipt.cell);
    const requiredCell = requiredByCell.get(key);
    if (
      requiredCell === undefined ||
      requiredCell.acceptanceKind !== receipt.cell.acceptanceKind
    ) {
      throw receiptError(
        "ERR_RECEIPT_COVERAGE",
        "A receipt cell does not match the canonical required cell",
      );
    }
    if (receiptByCell.has(key)) {
      throw receiptError("ERR_RECEIPT_COVERAGE", "The run contains duplicate cell receipts");
    }
    if (path !== receiptPathForCell(receipt.cell)) {
      throw receiptError("ERR_RECEIPT_COVERAGE", "A receipt filename does not match its canonical cell");
    }
    validateStateRules(receipt, requiredCells);
    await verifyReceiptEvidence(options.runDirectory, receipt, runRoot);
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

  const requiredKeys = new Set(requiredByCell.keys());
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
  if (identityJson(identity.provenance) !== identityJson(currentArtifacts.persisted)) {
    throw receiptError(
      "ERR_RECEIPT_INTEGRITY",
      "Current product artifacts no longer match the receipt provenance",
    );
  }
  const [fixtureHashes, driverHashes] = await Promise.all([
    verifyNamedHashes(
      identity.fixtureHashes,
      "receipt.fixtureHashes",
      currentArtifacts.repositoryRoot,
    ),
    verifyNamedHashes(
      identity.driverHashes,
      "receipt.driverHashes",
      currentArtifacts.repositoryRoot,
    ),
  ]);
  if (
    identityJson(fixtureHashes) !== identityJson(identity.fixtureHashes) ||
    identityJson(driverHashes) !== identityJson(identity.driverHashes)
  ) {
    throw receiptError(
      "ERR_RECEIPT_INTEGRITY",
      "Current fixture or driver hashes no longer match the receipt identity",
    );
  }
  const index = {
    schemaVersion: 1,
    kind: "run-index",
    ...identity,
    receipts: ordered.map(({ record }) => record),
    counts: countReceipts(orderedReceipts),
  };
  const bytes = serializeJson(index);
  const targetContext = await resolveCreateTarget(
    options.runDirectory,
    "index.json",
    undefined,
    runRoot,
  );
  return createOnlyAtomic({
    ...targetContext,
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
  const runRoot = await captureRunRoot(options.runDirectory);
  const root = runRoot.path;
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
      runRoot,
      root,
      path: canonical,
      markerBuffers,
      chunkSize,
      counters,
    });
  }
  return counters;
}
