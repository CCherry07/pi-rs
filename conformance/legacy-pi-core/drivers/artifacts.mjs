import { execFile } from "node:child_process";
import { createHash } from "node:crypto";
import { constants } from "node:fs";
import { access, lstat, open, readFile, realpath } from "node:fs/promises";
import { devNull } from "node:os";
import {
  basename,
  dirname,
  extname,
  isAbsolute,
  relative,
  resolve,
  sep,
} from "node:path";
import { promisify } from "node:util";

import { LEGACY_ORACLE_COMMIT } from "./manifest.mjs";

const execFileAsync = promisify(execFile);
const noFollow = constants.O_NOFOLLOW ?? 0;

/**
 * @typedef {{path: string, sha256: string}} VerifiedArtifact
 * @typedef {{commit: string, dirty: boolean}} SourceIdentity
 * @typedef {SourceIdentity & {expectedCommit: string, matchesExpectedCommit: boolean}} LegacySourceIdentity
 * @typedef {{repositoryRoot: string, legacyDir: string, rustCli: VerifiedArtifact, nodeCli: VerifiedArtifact, nativeBinding: VerifiedArtifact, rust: SourceIdentity, legacy: LegacySourceIdentity}} ArtifactSet
 */

function fail(message) {
  throw new TypeError(`Cannot resolve legacy Pi core artifacts: ${message}`);
}

function requirePath(value, label) {
  if (typeof value !== "string" || value.length === 0) {
    fail(`${label} must be a non-empty path`);
  }
}

function isContained(root, candidate) {
  const child = relative(root, candidate);
  return child === "" || (!isAbsolute(child) && child !== ".." && !child.startsWith(`..${sep}`));
}

async function canonicalDirectory(value, label) {
  requirePath(value, label);
  let canonical;
  try {
    canonical = await realpath(value);
    if (!(await lstat(canonical)).isDirectory()) fail(`${label} must be a directory`);
  } catch (error) {
    if (error instanceof TypeError && error.message.startsWith("Cannot resolve legacy Pi core artifacts:")) {
      throw error;
    }
    fail(`${label} does not exist or is not accessible`);
  }
  return canonical;
}

function explicitArtifactPath(repositoryRoot, value, label) {
  requirePath(value, label);
  if (!isAbsolute(value) && dirname(value) === ".") {
    fail(`${label} must be an explicit path`);
  }
  return isAbsolute(value) ? value : resolve(repositoryRoot, value);
}

async function canonicalArtifact(repositoryRoot, allowedRoot, value, label, executable) {
  const requestedPath = explicitArtifactPath(repositoryRoot, value, label);
  let canonical;
  try {
    canonical = await realpath(requestedPath);
  } catch {
    fail(`${label} does not exist`);
  }

  if (!isContained(allowedRoot, canonical)) {
    const boundary = label === "nodeCli" ? "repositoryRoot/packages/pi" : "repositoryRoot";
    fail(`${label} must ${label === "nodeCli" ? "come from" : "stay within"} ${boundary}`);
  }

  let status;
  try {
    status = await lstat(canonical);
  } catch {
    fail(`${label} became unavailable during verification`);
  }
  if (!status.isFile()) fail(`${label} must be a regular file`);

  if (executable && process.platform !== "win32") {
    try {
      await access(canonical, constants.X_OK);
    } catch {
      fail(`${label} must be executable`);
    }
  }

  return canonical;
}

async function hasWindowsPeSignature(handle, status) {
  if (status.size < 64n) return false;
  const dosHeader = Buffer.alloc(64);
  const dosRead = await handle.read(dosHeader, 0, dosHeader.length, 0);
  if (dosRead.bytesRead !== dosHeader.length || dosHeader.toString("ascii", 0, 2) !== "MZ") {
    return false;
  }

  const peOffset = dosHeader.readUInt32LE(0x3c);
  if (BigInt(peOffset) + 4n > status.size) return false;
  const peSignature = Buffer.alloc(4);
  const peRead = await handle.read(peSignature, 0, peSignature.length, peOffset);
  return (
    peRead.bytesRead === peSignature.length &&
    peSignature.equals(Buffer.from("PE\0\0", "binary"))
  );
}

function sameFileIdentity(left, right) {
  return (
    left.dev === right.dev &&
    left.ino === right.ino &&
    left.size === right.size &&
    left.mtimeNs === right.mtimeNs &&
    left.ctimeNs === right.ctimeNs
  );
}

async function hashOpenFile(path) {
  const handle = await open(path, constants.O_RDONLY | noFollow);
  try {
    const before = await handle.stat({ bigint: true });
    if (!before.isFile()) throw new Error("Artifact is not a regular file");
    const windowsPe = await hasWindowsPeSignature(handle, before);

    const hash = createHash("sha256");
    const stream = handle.createReadStream({ autoClose: false });
    for await (const chunk of stream) hash.update(chunk);

    const after = await handle.stat({ bigint: true });
    if (!sameFileIdentity(before, after)) throw new Error("Artifact changed while hashing");
    return { sha256: hash.digest("hex"), status: after, windowsPe };
  } finally {
    await handle.close();
  }
}

/**
 * Stream a file into SHA-256 without trusting caller or build metadata.
 *
 * @param {string} path
 * @returns {Promise<string>}
 */
export async function sha256File(path) {
  return (await hashOpenFile(path)).sha256;
}

async function verifyPathStillNamesFile(path, expectedStatus, label) {
  let current;
  try {
    current = await lstat(path, { bigint: true });
  } catch {
    fail(`${label} changed or became unreadable during verification`);
  }
  if (!current.isFile() || !sameFileIdentity(expectedStatus, current)) {
    fail(`${label} changed or became unreadable during verification`);
  }
}

async function readOptionalChecksum(path, allowedRoot, label) {
  const sidecarPath = `${path}.sha256`;
  try {
    await lstat(sidecarPath);
  } catch (error) {
    if (error && typeof error === "object" && error.code === "ENOENT") return undefined;
    fail(`${label} checksum metadata is not accessible`);
  }

  let canonicalSidecar;
  try {
    canonicalSidecar = await realpath(sidecarPath);
  } catch {
    fail(`${label} checksum metadata is not accessible`);
  }
  if (!isContained(allowedRoot, canonicalSidecar)) {
    fail(`${label} checksum metadata must stay within its artifact root`);
  }

  let status;
  let contents;
  try {
    status = await lstat(canonicalSidecar);
    if (!status.isFile()) fail(`${label} checksum metadata must be a regular file`);
    contents = await readFile(canonicalSidecar, "utf8");
  } catch (error) {
    if (error instanceof TypeError && error.message.startsWith("Cannot resolve legacy Pi core artifacts:")) {
      throw error;
    }
    fail(`${label} checksum metadata is not readable`);
  }

  const match = /^([0-9a-fA-F]{64})[ \t]+\*?([^\r\n]+)\r?\n?$/.exec(contents);
  if (!match || match[2] !== basename(path)) {
    fail(`${label} checksum metadata is invalid`);
  }
  return match[1].toLowerCase();
}

async function verifyArtifactHash(path, allowedRoot, label) {
  let hashed;
  try {
    hashed = await hashOpenFile(path);
  } catch {
    fail(`${label} changed or became unreadable during verification`);
  }
  await verifyPathStillNamesFile(path, hashed.status, label);

  if (process.platform === "win32" && label === "rustCli") {
    if (extname(path).toLowerCase() !== ".exe" || !hashed.windowsPe) {
      fail("rustCli must be a Windows PE executable");
    }
  }
  if (process.platform === "win32" && label === "nodeCli") {
    const extension = extname(path).toLowerCase();
    if (![".cjs", ".js", ".mjs"].includes(extension)) {
      fail("nodeCli must be a readable Node script (.js, .mjs, or .cjs)");
    }
  }

  const expected = await readOptionalChecksum(path, allowedRoot, label);
  if (expected !== undefined && expected !== hashed.sha256) {
    fail(`${label} checksum metadata does not match the artifact`);
  }
  return hashed;
}

function gitEnvironment() {
  const environment = { ...process.env };
  const repositoryOverrides = new Set([
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
  ]);
  for (const name of Object.keys(environment)) {
    if (
      repositoryOverrides.has(name) ||
      name === "GIT_CONFIG" ||
      name === "GIT_CONFIG_PARAMETERS" ||
      name.startsWith("GIT_CONFIG_")
    ) {
      delete environment[name];
    }
  }
  environment.GIT_CONFIG_GLOBAL = devNull;
  environment.GIT_CONFIG_NOSYSTEM = "1";
  environment.GIT_OPTIONAL_LOCKS = "0";
  return environment;
}

async function runGit(root, arguments_, label) {
  try {
    return await execFileAsync("git", ["-C", root, ...arguments_], {
      encoding: "utf8",
      env: gitEnvironment(),
      windowsHide: true,
    });
  } catch {
    fail(`${label} must be a readable Git worktree`);
  }
}

async function sourceIdentity(root, label) {
  const topLevel = (await runGit(root, ["rev-parse", "--show-toplevel"], label)).stdout.trim();
  let canonicalTopLevel;
  try {
    canonicalTopLevel = await realpath(topLevel);
  } catch {
    fail(`${label} Git worktree root is not accessible`);
  }
  if (canonicalTopLevel !== root) fail(`${label} must be the Git worktree root`);

  const statusArguments = [
    "status",
    "--porcelain=v1",
    "--untracked-files=all",
    "--ignore-submodules=none",
  ];
  const commitBefore = (await runGit(root, ["rev-parse", "HEAD"], label)).stdout.trim();
  const statusBefore = (await runGit(root, statusArguments, label)).stdout;
  const commitMiddle = (await runGit(root, ["rev-parse", "HEAD"], label)).stdout.trim();
  const statusAfter = (await runGit(root, statusArguments, label)).stdout;
  const commitAfter = (await runGit(root, ["rev-parse", "HEAD"], label)).stdout.trim();

  for (const commit of [commitBefore, commitMiddle, commitAfter]) {
    if (!/^[0-9a-f]{40}$/.test(commit)) fail(`${label} returned an invalid Git commit`);
  }
  if (
    commitBefore !== commitMiddle ||
    commitMiddle !== commitAfter ||
    statusBefore !== statusAfter
  ) {
    fail(`${label} changed during verification`);
  }
  return { commit: commitAfter, dirty: statusAfter.length > 0, status: statusAfter };
}

function sameSourceIdentity(left, right) {
  return left.commit === right.commit && left.status === right.status;
}

function publicSourceIdentity(source) {
  return { commit: source.commit, dirty: source.dirty };
}

/**
 * Resolve and verify explicitly selected Rust and Legacy product inputs.
 *
 * @param {{repositoryRoot: string, legacyDir: string, rustCli: string, nodeCli: string, nativeBinding: string, formal: boolean}} options
 * @returns {Promise<ArtifactSet>}
 */
export async function resolveArtifacts(options) {
  if (options === null || typeof options !== "object" || Array.isArray(options)) {
    fail("options must be an object");
  }
  const { repositoryRoot, legacyDir, rustCli, nodeCli, nativeBinding, formal } = options;
  if (typeof formal !== "boolean") fail("formal must be a boolean");

  const canonicalRepositoryRoot = await canonicalDirectory(repositoryRoot, "repositoryRoot");
  const canonicalLegacyDir = await canonicalDirectory(legacyDir, "legacyDir");
  const nodePackageRoot = await canonicalDirectory(
    resolve(canonicalRepositoryRoot, "packages/pi"),
    "repositoryRoot/packages/pi",
  );
  if (!isContained(canonicalRepositoryRoot, nodePackageRoot)) {
    fail("repositoryRoot/packages/pi must stay within repositoryRoot");
  }

  const canonicalRustCli = await canonicalArtifact(
    canonicalRepositoryRoot,
    canonicalRepositoryRoot,
    rustCli,
    "rustCli",
    true,
  );
  const canonicalNodeCli = await canonicalArtifact(
    canonicalRepositoryRoot,
    nodePackageRoot,
    nodeCli,
    "nodeCli",
    true,
  );
  const canonicalNativeBinding = await canonicalArtifact(
    canonicalRepositoryRoot,
    canonicalRepositoryRoot,
    nativeBinding,
    "nativeBinding",
    false,
  );

  const [rustCliEvidence, nodeCliEvidence, nativeBindingEvidence, rust, legacy] = await Promise.all([
    verifyArtifactHash(canonicalRustCli, canonicalRepositoryRoot, "rustCli"),
    verifyArtifactHash(canonicalNodeCli, nodePackageRoot, "nodeCli"),
    verifyArtifactHash(canonicalNativeBinding, canonicalRepositoryRoot, "nativeBinding"),
    sourceIdentity(canonicalRepositoryRoot, "repositoryRoot"),
    sourceIdentity(canonicalLegacyDir, "legacyDir"),
  ]);

  const [finalRust, finalLegacy] = await Promise.all([
    sourceIdentity(canonicalRepositoryRoot, "repositoryRoot"),
    sourceIdentity(canonicalLegacyDir, "legacyDir"),
  ]);
  if (!sameSourceIdentity(rust, finalRust)) fail("repositoryRoot changed during verification");
  if (!sameSourceIdentity(legacy, finalLegacy)) fail("legacyDir changed during verification");

  await Promise.all([
    verifyPathStillNamesFile(canonicalRustCli, rustCliEvidence.status, "rustCli"),
    verifyPathStillNamesFile(canonicalNodeCli, nodeCliEvidence.status, "nodeCli"),
    verifyPathStillNamesFile(
      canonicalNativeBinding,
      nativeBindingEvidence.status,
      "nativeBinding",
    ),
  ]);

  const rustIdentity = publicSourceIdentity(finalRust);
  const legacyIdentity = publicSourceIdentity(finalLegacy);
  const matchesExpectedCommit = legacyIdentity.commit === LEGACY_ORACLE_COMMIT;
  if (formal) {
    if (!matchesExpectedCommit) {
      fail("Legacy source commit does not match the required oracle");
    }
    if (legacyIdentity.dirty) fail("Legacy source worktree must be clean for formal runs");
    if (rustIdentity.dirty) fail("Rust source worktree must be clean for formal runs");
  }

  return {
    repositoryRoot: canonicalRepositoryRoot,
    legacyDir: canonicalLegacyDir,
    rustCli: { path: canonicalRustCli, sha256: rustCliEvidence.sha256 },
    nodeCli: { path: canonicalNodeCli, sha256: nodeCliEvidence.sha256 },
    nativeBinding: { path: canonicalNativeBinding, sha256: nativeBindingEvidence.sha256 },
    rust: rustIdentity,
    legacy: {
      ...legacyIdentity,
      expectedCommit: LEGACY_ORACLE_COMMIT,
      matchesExpectedCommit,
    },
  };
}
