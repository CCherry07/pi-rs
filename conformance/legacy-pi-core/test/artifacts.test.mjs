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
import { fileURLToPath, pathToFileURL } from "node:url";

import { resolveArtifacts, sha256File } from "../drivers/artifacts.mjs";
import { LEGACY_ORACLE_COMMIT } from "../drivers/manifest.mjs";

const execFileAsync = promisify(execFile);
const testDirectory = dirname(fileURLToPath(import.meta.url));
const workspaceRoot = resolve(testDirectory, "../../..");
const legacyOracleRepository = join(workspaceRoot, "legacy/pi");
const artifactsDriverUrl = pathToFileURL(
  join(testDirectory, "../drivers/artifacts.mjs"),
).href;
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

async function runInstrumentedResolver(script, value) {
  const { stdout } = await execFileAsync(
    process.execPath,
    ["--input-type=module", "--eval", script],
    {
      encoding: "utf8",
      env: {
        ...process.env,
        ARTIFACT_OPTIONS: JSON.stringify(options(value)),
        ARTIFACTS_DRIVER_URL: artifactsDriverUrl,
        CANONICAL_REPOSITORY_ROOT: await realpath(value.repositoryRoot),
        MUTATION_TARGET: await realpath(value.nativeBinding),
      },
      maxBuffer: 1024 * 1024,
    },
  );
  return JSON.parse(stdout);
}

async function runPlatformResolver(value, platform) {
  return runInstrumentedResolver(
    `
      Object.defineProperty(process, "platform", { value: ${JSON.stringify(platform)} });
      const { resolveArtifacts } = await import(process.env.ARTIFACTS_DRIVER_URL);
      try {
        const result = await resolveArtifacts(JSON.parse(process.env.ARTIFACT_OPTIONS));
        process.stdout.write(JSON.stringify({ ok: true, result }));
      } catch (error) {
        process.stdout.write(JSON.stringify({ ok: false, error: error.message }));
      }
    `,
    value,
  );
}

function minimalWindowsExecutable() {
  const bytes = Buffer.alloc(128);
  bytes.write("MZ", 0, "ascii");
  bytes.writeUInt32LE(64, 0x3c);
  bytes.write("PE\0\0", 64, "binary");
  return bytes;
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

test("rejects malformed or escaping adjacent checksum metadata", async (t) => {
  const cases = [
    {
      name: "malformed hash",
      prepare: async (value, checksumPath) => {
        await writeFile(checksumPath, `not-a-sha256  ${basename(value.nativeBinding)}\n`);
      },
      pattern: /nativeBinding checksum metadata is invalid/,
    },
    {
      name: "wrong filename",
      prepare: async (value, checksumPath) => {
        await writeFile(checksumPath, `${await digest(value.nativeBinding)}  other.node\n`);
      },
      pattern: /nativeBinding checksum metadata is invalid/,
    },
    {
      name: "extra lines",
      prepare: async (value, checksumPath) => {
        const hash = await digest(value.nativeBinding);
        await writeFile(
          checksumPath,
          `${hash}  ${basename(value.nativeBinding)}\n${hash}  ${basename(value.nativeBinding)}\n`,
        );
      },
      pattern: /nativeBinding checksum metadata is invalid/,
    },
    {
      name: "non-file metadata",
      prepare: async (_value, checksumPath) => {
        await mkdir(checksumPath);
      },
      pattern: /nativeBinding checksum metadata must be a regular file/,
    },
    {
      name: "escaping symlink",
      prepare: async (value, checksumPath) => {
        const outsideDirectory = join(value.root, "outside-checksum-metadata");
        await mkdir(outsideDirectory);
        await directoryLink(outsideDirectory, checksumPath);
      },
      pattern: /nativeBinding checksum metadata must stay within its artifact root/,
    },
  ];

  for (const value_ of cases) {
    await t.test(value_.name, async (t) => {
      const value = await fixture(t);
      const checksumPath = `${value.nativeBinding}.sha256`;
      await value_.prepare(value, checksumPath);

      await rejection(resolveArtifacts(options(value)), value_.pattern, [checksumPath]);
    });
  }
});

test("rejects an artifact replaced after its initial verification", async (t) => {
  const value = await fixture(t);
  const payload = await runInstrumentedResolver(
    `
      import fs from "node:fs";
      import { syncBuiltinESMExports } from "node:module";

      const target = process.env.MUTATION_TARGET;
      const originalLstat = fs.promises.lstat.bind(fs.promises);
      let triggered = false;
      fs.promises.lstat = async (path, options) => {
        const status = await originalLstat(path, options);
        if (!triggered && path === target && options?.bigint === true) {
          triggered = true;
          queueMicrotask(() => fs.writeFileSync(target, "replaced-after-initial-check\\n"));
        }
        return status;
      };
      syncBuiltinESMExports();

      const { resolveArtifacts } = await import(process.env.ARTIFACTS_DRIVER_URL);
      let result;
      try {
        await resolveArtifacts(JSON.parse(process.env.ARTIFACT_OPTIONS));
        result = { ok: true };
      } catch (error) {
        result = { ok: false, error: error.message };
      }
      process.stdout.write(JSON.stringify({ ...result, triggered }));
    `,
    value,
  );

  assert.equal(payload.triggered, true);
  assert.equal(payload.ok, false);
  assert.match(payload.error, /nativeBinding changed or became unreadable during verification/);
});

test("rejects a source checkout that advances after its initial snapshot", async (t) => {
  const value = await fixture(t);
  const payload = await runInstrumentedResolver(
    `
      import childProcess from "node:child_process";
      import fs from "node:fs";
      import { syncBuiltinESMExports } from "node:module";
      import { devNull } from "node:os";
      import { join } from "node:path";
      import { promisify } from "node:util";

      const resolverOptions = JSON.parse(process.env.ARTIFACT_OPTIONS);
      const root = process.env.CANONICAL_REPOSITORY_ROOT;
      const originalExecFile = childProcess.execFile.bind(childProcess);
      const originalExecFileSync = childProcess.execFileSync.bind(childProcess);
      let triggered = false;

      function isTargetStatus(command, arguments_) {
        if (triggered || command !== "git" || arguments_[0] !== "-C" || arguments_[1] !== root) {
          return false;
        }
        const operation = arguments_.slice(2);
        return operation[0] === "status";
      }

      function advanceRepository() {
        triggered = true;
        fs.writeFileSync(join(root, "snapshot-advanced"), "new commit\\n");
        const environment = {
          ...process.env,
          GIT_CONFIG_GLOBAL: devNull,
          GIT_CONFIG_NOSYSTEM: "1",
        };
        originalExecFileSync("git", ["-C", root, "add", "--all"], { env: environment });
        originalExecFileSync(
          "git",
          [
            "-C",
            root,
            "-c",
            "user.name=Pi Conformance",
            "-c",
            "user.email=pi-conformance@example.invalid",
            "commit",
            "--quiet",
            "-m",
            "advance snapshot",
          ],
          { env: environment },
        );
      }

      const instrumentedExecFile = (command, arguments_, options, callback) => {
        if (!isTargetStatus(command, arguments_)) {
          return originalExecFile(command, arguments_, options, callback);
        }
        return originalExecFile(command, arguments_, options, (error, stdout, stderr) => {
          if (!error) advanceRepository();
          callback(error, stdout, stderr);
        });
      };
      instrumentedExecFile[promisify.custom] = (command, arguments_, options) =>
        new Promise((resolve, reject) => {
          instrumentedExecFile(command, arguments_, options, (error, stdout, stderr) => {
            if (error) reject(error);
            else resolve({ stdout, stderr });
          });
        });
      childProcess.execFile = instrumentedExecFile;
      syncBuiltinESMExports();

      const { resolveArtifacts } = await import(process.env.ARTIFACTS_DRIVER_URL);
      let result;
      try {
        await resolveArtifacts(resolverOptions);
        result = { ok: true };
      } catch (error) {
        result = { ok: false, error: error.message };
      }
      process.stdout.write(JSON.stringify({ ...result, triggered }));
    `,
    value,
  );

  assert.equal(payload.triggered, true);
  assert.equal(payload.ok, false);
  assert.match(payload.error, /repositoryRoot changed during verification/);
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

test("formal resolution includes untracked files despite local status configuration", async (t) => {
  const value = await fixture(t, { pinnedLegacy: true });
  await git(["-C", value.repositoryRoot, "config", "status.showUntrackedFiles", "no"]);
  await writeFile(join(value.repositoryRoot, "untracked-hidden-by-local-config"), "dirty\n");

  await rejection(
    resolveArtifacts(options(value, { formal: true })),
    /Rust source worktree must be clean for formal runs/,
  );
});

test("formal resolution ignores injected Git configuration that hides untracked files", async (t) => {
  const value = await fixture(t, { pinnedLegacy: true });
  const untrackedName = "untracked-hidden-by-injected-config";
  const excludesPath = join(value.root, "injected-global-excludes");
  await writeFile(join(value.repositoryRoot, untrackedName), "dirty\n");
  await writeFile(excludesPath, `${untrackedName}\n`);

  const injected = {
    GIT_CONFIG_COUNT: "1",
    GIT_CONFIG_KEY_0: "core.excludesFile",
    GIT_CONFIG_VALUE_0: excludesPath,
  };
  const original = Object.fromEntries(
    Object.keys(injected).map((name) => [name, process.env[name]]),
  );
  Object.assign(process.env, injected);
  t.after(() => {
    for (const [name, value_] of Object.entries(original)) {
      if (value_ === undefined) delete process.env[name];
      else process.env[name] = value_;
    }
  });

  await rejection(
    resolveArtifacts(options(value, { formal: true })),
    /Rust source worktree must be clean for formal runs/,
  );
});

test("formal resolution ignores ambient global Git excludes", async (t) => {
  const value = await fixture(t, { pinnedLegacy: true });
  const untrackedName = "untracked-hidden-by-ambient-config";
  const excludesPath = join(value.root, "ambient-global-excludes");
  const ambientHome = join(value.root, "ambient-home");
  const ambientXdg = join(value.root, "ambient-xdg");
  const homeConfig = join(ambientHome, ".gitconfig");
  const xdgConfig = join(ambientXdg, "git/config");
  await mkdir(ambientHome, { recursive: true });
  await mkdir(dirname(xdgConfig), { recursive: true });
  await writeFile(join(value.repositoryRoot, untrackedName), "dirty\n");
  await writeFile(excludesPath, `${untrackedName}\n`);
  await git(["config", "--file", homeConfig, "core.excludesFile", excludesPath]);
  await git(["config", "--file", xdgConfig, "core.excludesFile", excludesPath]);

  const ambient = {
    HOME: ambientHome,
    XDG_CONFIG_HOME: ambientXdg,
  };
  const original = Object.fromEntries(
    Object.keys(ambient).map((name) => [name, process.env[name]]),
  );
  Object.assign(process.env, ambient);
  t.after(() => {
    for (const [name, value_] of Object.entries(original)) {
      if (value_ === undefined) delete process.env[name];
      else process.env[name] = value_;
    }
  });

  await rejection(
    resolveArtifacts(options(value, { formal: true })),
    /Rust source worktree must be clean for formal runs/,
  );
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

test("Windows rejects a text file as the standalone Rust product", async (t) => {
  const value = await fixture(t);

  const payload = await runPlatformResolver(value, "win32");

  assert.equal(payload.ok, false);
  assert.match(payload.error, /rustCli must be a Windows PE executable/);
});

test("Windows accepts a PE standalone product and a readable Node script", async (t) => {
  const value = await fixture(t);
  const windowsRustCli = join(value.repositoryRoot, "target/debug/pi.exe");
  await writeFile(windowsRustCli, minimalWindowsExecutable());
  await chmod(windowsRustCli, 0o755);
  await chmod(value.nodeCli, 0o644);

  const payload = await runPlatformResolver(
    { ...value, rustCli: windowsRustCli },
    "win32",
  );

  assert.equal(payload.ok, true, payload.error);
  assert.equal(payload.result.rustCli.path, await realpath(windowsRustCli));
  assert.equal(payload.result.nodeCli.path, await realpath(value.nodeCli));
});

test("Windows rejects a Node CLI without a JavaScript module suffix", async (t) => {
  const value = await fixture(t);
  const windowsRustCli = join(value.repositoryRoot, "target/debug/pi.exe");
  const invalidNodeCli = join(value.repositoryRoot, "packages/pi/dist/bin/pi.txt");
  await writeFile(windowsRustCli, minimalWindowsExecutable());
  await chmod(windowsRustCli, 0o755);
  await writeExecutable(invalidNodeCli, value.markerPath);

  const payload = await runPlatformResolver(
    { ...value, rustCli: windowsRustCli, nodeCli: invalidNodeCli },
    "win32",
  );

  assert.equal(payload.ok, false);
  assert.match(payload.error, /nodeCli must be a readable Node script/);
});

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
