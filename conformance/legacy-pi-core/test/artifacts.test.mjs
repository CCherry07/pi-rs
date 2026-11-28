import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { createHash } from "node:crypto";
import { constants } from "node:fs";
import {
  access,
  chmod,
  mkdir,
  mkdtemp,
  readFile,
  realpath,
  rm,
  symlink,
  writeFile,
} from "node:fs/promises";
import { devNull, tmpdir } from "node:os";
import { basename, delimiter, dirname, join, relative, resolve } from "node:path";
import test from "node:test";
import { promisify } from "node:util";
import { fileURLToPath } from "node:url";

import { resolveArtifacts, sha256File } from "../drivers/artifacts.mjs";
import { LEGACY_ORACLE_COMMIT } from "../drivers/manifest.mjs";

const execFileAsync = promisify(execFile);
const testDirectory = dirname(fileURLToPath(import.meta.url));
const workspaceRoot = resolve(testDirectory, "../../..");
const legacyOracleRepository = join(workspaceRoot, "legacy/pi");
const gitEnvironment = {
  ...process.env,
  GIT_AUTHOR_DATE: "2026-11-28T00:00:00Z",
  GIT_COMMITTER_DATE: "2026-11-28T00:00:00Z",
  GIT_CONFIG_GLOBAL: devNull,
  GIT_CONFIG_NOSYSTEM: "1",
};

async function git(arguments_, options = {}) {
  return execFileAsync("git", arguments_, {
    encoding: "utf8",
    env: gitEnvironment,
    ...options,
  });
}

async function writeExecutable(path, markerPath) {
  await mkdir(dirname(path), { recursive: true });
  const body = markerPath
    ? `#!/usr/bin/env node\nimport { writeFileSync } from "node:fs";\nwriteFileSync(${JSON.stringify(markerPath)}, "spawned");\n`
    : "#!/usr/bin/env node\nprocess.exitCode = 0;\n";
  await writeFile(path, body);
  await chmod(path, 0o755);
}

async function initializeRepository(path) {
  await mkdir(path, { recursive: true });
  await git(["init", "--quiet", path]);
}

async function commitAll(path, message = "fixture") {
  await git(["-C", path, "add", "--all"]);
  await git([
    "-C",
    path,
    "-c",
    "user.name=Pi Conformance",
    "-c",
    "user.email=pi-conformance@example.invalid",
    "commit",
    "--quiet",
    "-m",
    message,
  ]);
}

async function createRustRepository(path, markerPath) {
  await initializeRepository(path);
  const rustCli = join(path, "target/debug/pi");
  const nodeCli = join(path, "packages/pi/dist/bin/pi.js");
  const nativeBinding = join(path, "packages/pi/pi-napi.fixture.node");
  await writeExecutable(rustCli, markerPath);
  await writeExecutable(nodeCli, markerPath);
  await writeFile(nativeBinding, "native-binding-v1\n");
  await commitAll(path, "rust fixture");
  return { repositoryRoot: path, rustCli, nodeCli, nativeBinding };
}

async function createUnpinnedLegacyRepository(path) {
  await initializeRepository(path);
  await writeFile(join(path, "README.md"), "unpinned legacy fixture\n");
  await commitAll(path, "legacy fixture");
  return path;
}

async function createPinnedLegacyRepository(path) {
  await initializeRepository(path);
  await git([
    "-C",
    path,
    "fetch",
    "--quiet",
    "--depth=1",
    legacyOracleRepository,
    LEGACY_ORACLE_COMMIT,
  ]);
  await git(["-C", path, "checkout", "--quiet", "--detach", "FETCH_HEAD"]);
  return path;
}

async function fixture(t, { pinnedLegacy = false } = {}) {
  const root = await mkdtemp(join(tmpdir(), "pi-artifacts-"));
  t.after(() => rm(root, { force: true, recursive: true }));
  const markerPath = join(root, "product-spawned");
  const rust = await createRustRepository(join(root, "rust repository"), markerPath);
  const legacyDir = pinnedLegacy
    ? await createPinnedLegacyRepository(join(root, "legacy repository"))
    : await createUnpinnedLegacyRepository(join(root, "legacy repository"));
  return { ...rust, legacyDir, markerPath, root };
}

function options(value, overrides = {}) {
  return {
    repositoryRoot: value.repositoryRoot,
    legacyDir: value.legacyDir,
    rustCli: value.rustCli,
    nodeCli: value.nodeCli,
    nativeBinding: value.nativeBinding,
    formal: false,
    ...overrides,
  };
}

async function digest(path) {
  return createHash("sha256").update(await readFile(path)).digest("hex");
}

async function rejection(promise, pattern, forbiddenPaths = []) {
  let error;
  try {
    await promise;
  } catch (caught) {
    error = caught;
  }
  assert.ok(error instanceof Error, "expected artifact resolution to reject");
  assert.match(error.message, pattern);
  for (const path of forbiddenPaths) {
    assert.equal(error.message.includes(path), false, "diagnostic exposed an artifact path");
  }
  return error;
}

async function assertMissing(path) {
  await assert.rejects(access(path, constants.F_OK), { code: "ENOENT" });
}

async function directoryLink(target, path) {
  await symlink(target, path, process.platform === "win32" ? "junction" : "dir");
}

test("sha256File hashes complete file bytes", async (t) => {
  const root = await mkdtemp(join(tmpdir(), "pi-sha256-"));
  t.after(() => rm(root, { force: true, recursive: true }));
  const path = join(root, "artifact.bin");
  const bytes = Buffer.alloc(256 * 1024 + 17);
  for (let index = 0; index < bytes.length; index += 1) bytes[index] = index % 251;
  await writeFile(path, bytes);

  assert.equal(await sha256File(path), createHash("sha256").update(bytes).digest("hex"));
});

test("resolves only the exact canonical repository artifacts", async (t) => {
  const value = await fixture(t);
  const repositoryLink = join(value.root, "rust-link");
  const legacyLink = join(value.root, "legacy-link");
  await directoryLink(value.repositoryRoot, repositoryLink);
  await directoryLink(value.legacyDir, legacyLink);

  const result = await resolveArtifacts({
    repositoryRoot: repositoryLink,
    legacyDir: legacyLink,
    rustCli: join(repositoryLink, relative(value.repositoryRoot, value.rustCli)),
    nodeCli: join(repositoryLink, relative(value.repositoryRoot, value.nodeCli)),
    nativeBinding: join(repositoryLink, relative(value.repositoryRoot, value.nativeBinding)),
    formal: false,
  });

  assert.deepEqual(result, {
    repositoryRoot: await realpath(value.repositoryRoot),
    legacyDir: await realpath(value.legacyDir),
    rustCli: {
      path: await realpath(value.rustCli),
      sha256: await digest(value.rustCli),
    },
    nodeCli: {
      path: await realpath(value.nodeCli),
      sha256: await digest(value.nodeCli),
    },
    nativeBinding: {
      path: await realpath(value.nativeBinding),
      sha256: await digest(value.nativeBinding),
    },
    rust: {
      commit: (await git(["-C", value.repositoryRoot, "rev-parse", "HEAD"])).stdout.trim(),
      dirty: false,
    },
    legacy: {
      commit: (await git(["-C", value.legacyDir, "rev-parse", "HEAD"])).stdout.trim(),
      dirty: false,
      expectedCommit: LEGACY_ORACLE_COMMIT,
      matchesExpectedCommit: false,
    },
  });
});

test("formal resolution accepts clean sources at the pinned Legacy commit", async (t) => {
  const value = await fixture(t, { pinnedLegacy: true });

  const result = await resolveArtifacts(options(value, { formal: true }));

  assert.equal(result.legacy.commit, LEGACY_ORACLE_COMMIT);
  assert.equal(result.legacy.matchesExpectedCommit, true);
  assert.equal(result.legacy.dirty, false);
  assert.equal(result.rust.dirty, false);
});

test("recomputes artifact hashes after bytes change", async (t) => {
  const value = await fixture(t);
  const before = await resolveArtifacts(options(value));

  await writeFile(value.nativeBinding, "native-binding-v2\n");
  const after = await resolveArtifacts(options(value));

  assert.notEqual(after.nativeBinding.sha256, before.nativeBinding.sha256);
  assert.equal(after.nativeBinding.sha256, await digest(value.nativeBinding));
  assert.equal(after.rust.dirty, true);
});

test("rejects stale adjacent SHA-256 metadata", async (t) => {
  const value = await fixture(t);
  const checksumPath = `${value.nativeBinding}.sha256`;
  const originalDigest = await digest(value.nativeBinding);
  await writeFile(checksumPath, `${originalDigest}  ${basename(value.nativeBinding)}\n`);
  await resolveArtifacts(options(value));

  await writeFile(value.nativeBinding, "mutated after checksum\n");

  await rejection(
    resolveArtifacts(options(value)),
    /nativeBinding checksum metadata does not match the artifact/,
    [value.nativeBinding, checksumPath],
  );
});

test("formal resolution rejects a mismatched Legacy commit before a product can run", async (t) => {
  const value = await fixture(t);

  await rejection(
    resolveArtifacts(options(value, { formal: true })),
    /Legacy source commit does not match the required oracle/,
  );
  await assertMissing(value.markerPath);
});

test("formal resolution rejects a dirty pinned Legacy worktree", async (t) => {
  const value = await fixture(t, { pinnedLegacy: true });
  await writeFile(join(value.legacyDir, "untracked-conformance-file"), "dirty\n");

  await rejection(
    resolveArtifacts(options(value, { formal: true })),
    /Legacy source worktree must be clean for formal runs/,
  );
  await assertMissing(value.markerPath);
});

test("formal resolution rejects a dirty Rust worktree", async (t) => {
  const value = await fixture(t, { pinnedLegacy: true });
  await writeFile(join(value.repositoryRoot, "untracked-conformance-file"), "dirty\n");

  await rejection(
    resolveArtifacts(options(value, { formal: true })),
    /Rust source worktree must be clean for formal runs/,
  );
  await assertMissing(value.markerPath);
});

test("routine resolution records dirty and mismatched source provenance", async (t) => {
  const value = await fixture(t);
  await writeFile(join(value.repositoryRoot, "untracked-rust-file"), "dirty\n");
  await writeFile(join(value.legacyDir, "untracked-legacy-file"), "dirty\n");

  const result = await resolveArtifacts(options(value));

  assert.equal(result.rust.dirty, true);
  assert.equal(result.legacy.dirty, true);
  assert.equal(result.legacy.matchesExpectedCommit, false);
});

test("rejects every missing artifact without searching for a substitute", async (t) => {
  const value = await fixture(t);
  const cases = [
    ["rustCli", join(value.repositoryRoot, "target/debug/missing-pi"), /rustCli does not exist/],
    ["nodeCli", join(value.repositoryRoot, "packages/pi/dist/bin/missing-pi.js"), /nodeCli does not exist/],
    ["nativeBinding", join(value.repositoryRoot, "target/debug/missing.node"), /nativeBinding does not exist/],
  ];

  for (const [field, path, pattern] of cases) {
    await rejection(resolveArtifacts(options(value, { [field]: path })), pattern, [path]);
  }
  await assertMissing(value.markerPath);
});

test(
  "rejects non-executable Rust and Node CLI artifacts",
  { skip: process.platform === "win32" },
  async (t) => {
    const value = await fixture(t);

    await chmod(value.rustCli, 0o644);
    await rejection(resolveArtifacts(options(value)), /rustCli must be executable/);
    await chmod(value.rustCli, 0o755);

    await chmod(value.nodeCli, 0o644);
    await rejection(resolveArtifacts(options(value)), /nodeCli must be executable/);
    await assertMissing(value.markerPath);
  },
);

test("rejects a relative artifact path that escapes the repository", async (t) => {
  const value = await fixture(t);
  const outside = join(value.root, "outside/pi");
  await writeExecutable(outside, value.markerPath);
  const escapingPath = relative(value.repositoryRoot, outside);
  assert.match(escapingPath, /^\.\./);

  await rejection(
    resolveArtifacts(options(value, { rustCli: escapingPath })),
    /rustCli must stay within repositoryRoot/,
    [outside],
  );
  await assertMissing(value.markerPath);
});

test("rejects a bare pi even when PATH contains an executable", async (t) => {
  const value = await fixture(t);
  const pathDirectory = join(value.root, "path-bin");
  const pathPi = join(pathDirectory, process.platform === "win32" ? "pi.exe" : "pi");
  await writeExecutable(pathPi, value.markerPath);
  const originalPath = process.env.PATH;
  process.env.PATH = `${pathDirectory}${delimiter}${originalPath ?? ""}`;
  t.after(() => {
    if (originalPath === undefined) delete process.env.PATH;
    else process.env.PATH = originalPath;
  });

  await rejection(
    resolveArtifacts(options(value, { rustCli: "pi" })),
    /rustCli must be an explicit path/,
  );
  await assertMissing(value.markerPath);
});

test("rejects a Node CLI from another package installation", async (t) => {
  const value = await fixture(t);
  const otherNodeCli = join(value.root, "other-installation/packages/pi/dist/bin/pi.js");
  await writeExecutable(otherNodeCli, value.markerPath);

  await rejection(
    resolveArtifacts(options(value, { nodeCli: otherNodeCli })),
    /nodeCli must come from repositoryRoot\/packages\/pi/,
    [otherNodeCli],
  );
  await assertMissing(value.markerPath);
});

test("rejects a Node CLI elsewhere inside the Rust repository", async (t) => {
  const value = await fixture(t);
  const misplacedNodeCli = join(value.repositoryRoot, "tools/pi.js");
  await writeExecutable(misplacedNodeCli, value.markerPath);

  await rejection(
    resolveArtifacts(options(value, { nodeCli: misplacedNodeCli })),
    /nodeCli must come from repositoryRoot\/packages\/pi/,
  );
  await assertMissing(value.markerPath);
});

test("rejects a native binding outside the requested repository build root", async (t) => {
  const value = await fixture(t);
  const outsideBinding = join(value.root, "outside/pi-napi.node");
  await mkdir(dirname(outsideBinding), { recursive: true });
  await writeFile(outsideBinding, "outside binding\n");

  await rejection(
    resolveArtifacts(options(value, { nativeBinding: outsideBinding })),
    /nativeBinding must stay within repositoryRoot/,
    [outsideBinding],
  );
});

test("canonical containment rejects symlink escapes", async (t) => {
  const value = await fixture(t);
  const outsideDirectory = join(value.root, "escaped-build");
  const outsideCli = join(outsideDirectory, "pi");
  await writeExecutable(outsideCli, value.markerPath);
  const link = join(value.repositoryRoot, "target/escaped-build");
  await mkdir(dirname(link), { recursive: true });
  await directoryLink(outsideDirectory, link);

  await rejection(
    resolveArtifacts(options(value, { rustCli: join(link, "pi") })),
    /rustCli must stay within repositoryRoot/,
    [outsideCli],
  );
  await assertMissing(value.markerPath);
});

test("containment does not accept a sibling whose name shares the root prefix", async (t) => {
  const value = await fixture(t);
  const siblingRoot = `${value.repositoryRoot}-other`;
  const siblingCli = join(siblingRoot, "target/debug/pi");
  await writeExecutable(siblingCli, value.markerPath);

  await rejection(
    resolveArtifacts(options(value, { rustCli: siblingCli })),
    /rustCli must stay within repositoryRoot/,
    [siblingCli],
  );
  await assertMissing(value.markerPath);
});
