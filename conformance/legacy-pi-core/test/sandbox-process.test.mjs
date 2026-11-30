import assert from "node:assert/strict";
import { constants } from "node:fs";
import {
  access,
  lstat,
  mkdir,
  mkdtemp,
  realpath,
  rm,
  symlink,
  writeFile,
} from "node:fs/promises";
import { createServer } from "node:http";
import { createConnection } from "node:net";
import { tmpdir } from "node:os";
import { dirname, isAbsolute, join, relative, resolve } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

import {
  SandboxPathError,
  createScenarioSandbox,
} from "../drivers/sandbox.mjs";
import {
  ProcessCancelledError,
  ProcessInputError,
  ProcessRegistry,
  ProcessSpawnError,
  ProcessTimeoutError,
  runBounded,
} from "../drivers/process-registry.mjs";

const optionalEnvironmentKeys = [
  "LANG",
  "LC_ALL",
  "LC_CTYPE",
  "TERM",
  "COLORTERM",
  "TZ",
];
const testDirectory = dirname(fileURLToPath(import.meta.url));
const processTreeFixture = resolve(testDirectory, "../fixtures/process-tree-child.mjs");

const forbiddenEnvironment = {
  ALL_PROXY: "http://secret-marker-proxy.invalid",
  ANTHROPIC_AUTH_TOKEN: "secret-marker-auth",
  AWS_PROFILE: "secret-marker-profile",
  CUSTOM_SECRET: "secret-marker-secret",
  GOOGLE_APPLICATION_CREDENTIALS: "/real/user/secret-marker-google.json",
  HTTP_PROXY: "http://secret-marker-http.invalid",
  HTTPS_PROXY: "http://secret-marker-https.invalid",
  NODE_EXTRA_CA_CERTS: "/real/user/secret-marker-ca.pem",
  NODE_OPTIONS: "--require=/real/user/secret-marker-hook.cjs",
  NODE_PATH: "/real/user/secret-marker-node-modules",
  NO_PROXY: "secret-marker-no-proxy.invalid",
  OPENAI_API_KEY: "secret-marker-provider",
  PI_RS_NATIVE_BINDING: "/real/user/secret-marker-binding.node",
  SERVICE_PASSWORD: "secret-marker-password",
  SSH_AUTH_SOCK: "/real/user/secret-marker-agent.sock",
};

async function exists(path) {
  return access(path, constants.F_OK).then(
    () => true,
    () => false,
  );
}

function assertContained(parent, child) {
  const pathFromParent = relative(parent, child);
  assert.equal(isAbsolute(pathFromParent), false);
  assert.notEqual(pathFromParent, "..");
  assert.equal(pathFromParent.startsWith(`..${process.platform === "win32" ? "\\" : "/"}`), false);
}

function expectedEnvironmentKeys(previousEnvironment) {
  const keys = [
    "HOME",
    "LOGNAME",
    "PATH",
    "PI_AGENT_DIR",
    "PWD",
    "TEMP",
    "TMP",
    "TMPDIR",
    "USER",
    "USERNAME",
    "USERPROFILE",
  ];
  for (const key of optionalEnvironmentKeys) {
    if (previousEnvironment[key]) keys.push(key);
  }
  if (process.platform === "win32") {
    keys.push("ComSpec", "HOMEDRIVE", "HOMEPATH", "PATHEXT", "SystemRoot", "WINDIR");
  }
  return keys.sort();
}

function replaceEnvironment(values) {
  const previous = new Map();
  for (const [key, value] of Object.entries(values)) {
    previous.set(key, process.env[key]);
    process.env[key] = value;
  }
  return () => {
    for (const [key, value] of previous) {
      if (value === undefined) delete process.env[key];
      else process.env[key] = value;
    }
  };
}

function parseJsonLines(value) {
  return value
    .split("\n")
    .filter(Boolean)
    .map((line) => JSON.parse(line));
}

function observeJsonLines(onRecord) {
  let buffer = "";
  return (chunk) => {
    buffer += chunk.toString("utf8");
    for (let newline = buffer.indexOf("\n"); newline !== -1; newline = buffer.indexOf("\n")) {
      const line = buffer.slice(0, newline);
      buffer = buffer.slice(newline + 1);
      if (line) onRecord(JSON.parse(line));
    }
  };
}

function processIsAlive(pid) {
  try {
    process.kill(pid, 0);
    return true;
  } catch (error) {
    if (error?.code === "ESRCH") return false;
    throw error;
  }
}

function forceKill(pid) {
  try {
    process.kill(pid, "SIGKILL");
  } catch (error) {
    if (error?.code !== "ESRCH") throw error;
  }
}

async function listenLoopback(server) {
  await new Promise((resolve, reject) => {
    server.once("error", reject);
    server.listen(0, "127.0.0.1", resolve);
  });
  const address = server.address();
  assert.ok(address && typeof address !== "string");
  return address.port;
}

async function assertPortClosed(port) {
  await new Promise((resolvePromise, reject) => {
    const socket = createConnection({ host: "127.0.0.1", port });
    socket.once("connect", () => {
      socket.destroy();
      reject(new Error("loopback listener still accepted connections"));
    });
    socket.once("error", (error) => {
      if (error?.code === "ECONNREFUSED") resolvePromise();
      else reject(error);
    });
  });
}

test("scenario sandbox isolates private directories and builds an allowlist-only environment", async (t) => {
  const parent = await mkdtemp(join(tmpdir(), "pi-sandbox-parent-"));
  t.after(() => rm(parent, { force: true, recursive: true }));

  const restoreEnvironment = replaceEnvironment({
    ...forbiddenEnvironment,
    COLORTERM: "truecolor",
    HOME: "/real/user/secret-marker-home",
    LANG: "C.UTF-8",
    PATH: "/real/user/secret-marker-bin",
    TERM: "xterm-256color",
    USERPROFILE: "C:\\real\\user\\secret-marker-profile",
  });
  t.after(restoreEnvironment);
  const sandboxInputEnvironment = { ...process.env };

  const sandbox = await createScenarioSandbox({
    root: parent,
    cellKey: "C02-01/text-stream/legacy/linux",
  });
  t.after(() => sandbox.dispose());

  const directories = [
    sandbox.home,
    sandbox.cwd,
    sandbox.agentDir,
    sandbox.sessionDir,
    sandbox.tempDir,
  ];
  assert.equal(new Set(directories).size, directories.length);
  const scenarioRoot = await realpath(dirname(sandbox.home));
  assertContained(await realpath(parent), scenarioRoot);
  if (process.platform !== "win32") {
    assert.equal((await lstat(scenarioRoot)).mode & 0o777, 0o700);
  }

  for (const directory of directories) {
    const canonical = await realpath(directory);
    assertContained(scenarioRoot, canonical);
    if (process.platform !== "win32") {
      assert.equal((await lstat(canonical)).mode & 0o777, 0o700);
    }
  }

  assert.deepEqual(Object.keys(sandbox.env).sort(), expectedEnvironmentKeys(sandboxInputEnvironment));
  assert.equal(sandbox.env.HOME, sandbox.home);
  assert.equal(sandbox.env.USERPROFILE, sandbox.home);
  assert.equal(sandbox.env.PI_AGENT_DIR, sandbox.agentDir);
  assert.equal(sandbox.env.PWD, sandbox.cwd);
  assert.equal(sandbox.env.TMPDIR, sandbox.tempDir);
  assert.equal(sandbox.env.TMP, sandbox.tempDir);
  assert.equal(sandbox.env.TEMP, sandbox.tempDir);
  assert.equal(sandbox.env.USER, "pi-conformance");
  assert.equal(sandbox.env.LOGNAME, "pi-conformance");
  assert.equal(sandbox.env.USERNAME, "pi-conformance");
  assert.equal(Object.values(sandbox.env).some((value) => value.includes("secret-marker")), false);
  for (const key of Object.keys(forbiddenEnvironment)) {
    assert.equal(Object.hasOwn(sandbox.env, key), false, `${key} escaped the allowlist`);
  }
  assert.equal(Object.isFrozen(sandbox.env), true);

  await Promise.all([sandbox.dispose(), sandbox.dispose(), sandbox.dispose()]);
  assert.equal(await exists(scenarioRoot), false);
  assert.equal(await exists(parent), true);
});

test("scenario sandbox contains hostile cell keys and rejects writable path escapes", async (t) => {
  const parent = await mkdtemp(join(tmpdir(), "pi-sandbox-paths-"));
  t.after(() => rm(parent, { force: true, recursive: true }));
  const outside = join(parent, "outside");
  await mkdir(outside, { mode: 0o700 });

  const sandbox = await createScenarioSandbox({
    root: parent,
    cellKey: "../../absolute/../escape",
  });
  t.after(() => sandbox.dispose());

  const scenarioRoot = await realpath(dirname(sandbox.home));
  assertContained(await realpath(parent), scenarioRoot);
  const writablePath = await sandbox.resolveWritablePath("nested/result.json");
  assert.equal(writablePath, resolve(sandbox.cwd, "nested/result.json"));
  assertContained(await realpath(sandbox.cwd), writablePath);

  await assert.rejects(
    sandbox.resolveWritablePath("../escape.json"),
    (error) => error instanceof SandboxPathError && error.code === "ERR_SANDBOX_PATH_ESCAPE",
  );
  await assert.rejects(
    sandbox.resolveWritablePath(resolve(parent, "absolute.json")),
    (error) => error instanceof SandboxPathError && error.code === "ERR_SANDBOX_PATH_ESCAPE",
  );
  await assert.rejects(
    sandbox.resolveWritablePath("C:\\outside\\absolute.json"),
    (error) => error instanceof SandboxPathError && error.code === "ERR_SANDBOX_PATH_ESCAPE",
  );
  await assert.rejects(
    sandbox.resolveWritablePath("nested/../escape.json"),
    (error) => error instanceof SandboxPathError && error.code === "ERR_SANDBOX_PATH_ESCAPE",
  );

  const link = join(sandbox.cwd, "outside-link");
  await symlink(outside, link, process.platform === "win32" ? "junction" : "dir");
  await assert.rejects(
    sandbox.resolveWritablePath("outside-link/result.json"),
    (error) => error instanceof SandboxPathError && error.code === "ERR_SANDBOX_PATH_ESCAPE",
  );
});

test("scenario sandbox rejects a broken outward symlink before a write can escape", async (t) => {
  const parent = await mkdtemp(join(tmpdir(), "pi-sandbox-broken-link-"));
  t.after(() => rm(parent, { force: true, recursive: true }));
  const sandbox = await createScenarioSandbox({ root: parent, cellKey: "broken-link" });
  t.after(() => sandbox.dispose());

  const outsideTarget =
    process.platform === "win32"
      ? join(parent, "missing-outside-directory")
      : join(parent, "missing-outside-file.txt");
  const link = join(sandbox.cwd, "broken-outward");
  await symlink(outsideTarget, link, process.platform === "win32" ? "junction" : "file");
  const relativeTarget = process.platform === "win32" ? "broken-outward/result.txt" : "broken-outward";

  await assert.rejects(
    async () => {
      const writablePath = await sandbox.resolveWritablePath(relativeTarget);
      await writeFile(writablePath, "escaped");
    },
    (error) => error instanceof SandboxPathError && error.code === "ERR_SANDBOX_PATH_ESCAPE",
  );
  assert.equal(await exists(outsideTarget), false);
});

test("scenario sandbox makes portable writable-path edge cases explicit", async (t) => {
  const parent = await mkdtemp(join(tmpdir(), "pi-sandbox-portable-paths-"));
  t.after(() => rm(parent, { force: true, recursive: true }));
  const sandbox = await createScenarioSandbox({ root: parent, cellKey: "portable-paths" });
  t.after(() => sandbox.dispose());

  const rejected = [
    { path: "nul\0file.txt", code: "ERR_SANDBOX_PATH_INVALID" },
    { path: "../cwd-sibling/result.txt", code: "ERR_SANDBOX_PATH_ESCAPE" },
    { path: "C:drive-relative\\result.txt", code: "ERR_SANDBOX_PATH_ESCAPE" },
    { path: "\\windows-rooted\\result.txt", code: "ERR_SANDBOX_PATH_ESCAPE" },
    { path: "\\\\server\\share\\result.txt", code: "ERR_SANDBOX_PATH_ESCAPE" },
  ];
  for (const fixture of rejected) {
    await assert.rejects(
      sandbox.resolveWritablePath(fixture.path),
      (error) => error instanceof SandboxPathError && error.code === fixture.code,
      fixture.path,
    );
  }

  assert.equal(
    await sandbox.resolveWritablePath("nested//double///result.json"),
    resolve(sandbox.cwd, "nested/double/result.json"),
  );
});

test("runBounded returns nonzero exits with bounded output and monotonic timing", async (t) => {
  const parent = await mkdtemp(join(tmpdir(), "pi-process-result-"));
  t.after(() => rm(parent, { force: true, recursive: true }));
  const sandbox = await createScenarioSandbox({ root: parent, cellKey: "bounded-output" });
  t.after(() => sandbox.dispose());

  const stdoutBytes = 512 * 1024 + 17;
  const stderrBytes = 512 * 1024 + 11;
  const result = await runBounded({
    command: process.execPath,
    args: [
      "--input-type=module",
      "--eval",
      `process.stdout.write(Buffer.alloc(${stdoutBytes}, 0x61)); process.stderr.write(Buffer.alloc(${stderrBytes}, 0x71)); process.exitCode = 7;`,
    ],
    cwd: sandbox.cwd,
    env: sandbox.env,
    maxOutputBytes: 8,
  });

  assert.equal(result.exitCode, 7);
  assert.equal(result.signal, null);
  assert.equal(result.stdout, "aaaaaaaa");
  assert.equal(result.stderr, "qqqqqqqq");
  assert.equal(result.stdoutBytes, stdoutBytes);
  assert.equal(result.stderrBytes, stderrBytes);
  assert.equal(result.stdoutTruncated, true);
  assert.equal(result.stderrTruncated, true);
  assert.ok(Number.isFinite(result.timing.startedAtMs));
  assert.ok(result.timing.spawnedAtMs >= result.timing.startedAtMs);
  assert.ok(result.timing.endedAtMs >= result.timing.spawnedAtMs);
  assert.equal(result.timing.durationMs, result.timing.endedAtMs - result.timing.startedAtMs);
});

test("runBounded defaults to an empty child environment instead of inheriting provider credentials", async (t) => {
  const parent = await mkdtemp(join(tmpdir(), "pi-process-environment-"));
  t.after(() => rm(parent, { force: true, recursive: true }));
  const restoreEnvironment = replaceEnvironment({
    OPENAI_API_KEY: "secret-marker-inherited-provider-key",
  });
  t.after(restoreEnvironment);

  const result = await runBounded({
    command: process.execPath,
    args: [
      "--input-type=module",
      "--eval",
      'process.stdout.write(process.env.OPENAI_API_KEY ?? "missing");',
    ],
    cwd: parent,
  });

  assert.equal(result.stdout, "missing");
});

test("runBounded reports pre-aborted cancellation without spawning or side effects", async (t) => {
  const parent = await mkdtemp(join(tmpdir(), "pi-process-pre-aborted-"));
  t.after(() => rm(parent, { force: true, recursive: true }));
  const marker = join(parent, "spawned.txt");
  const registry = new ProcessRegistry();
  const originalSpawn = registry.spawn.bind(registry);
  let spawnCalls = 0;
  registry.spawn = (spec) => {
    spawnCalls += 1;
    return originalSpawn(spec);
  };
  let closeCalls = 0;
  registry.registerCloseable(() => {
    closeCalls += 1;
  });
  const controller = new AbortController();
  const reason = new Error("cancelled before spawn");
  controller.abort(reason);

  await assert.rejects(
    runBounded({
      registry,
      command: process.execPath,
      args: [
        "--input-type=module",
        "--eval",
        `await import("node:fs/promises").then(({ writeFile }) => writeFile(${JSON.stringify(marker)}, "spawned"));`,
      ],
      cwd: parent,
      env: {},
      signal: controller.signal,
    }),
    (error) =>
      error instanceof ProcessCancelledError &&
      error.reason === reason &&
      error.result.exitCode === null &&
      error.result.signal === null &&
      error.result.stdout === "" &&
      error.result.stderr === "" &&
      error.result.stdoutBytes === 0 &&
      error.result.stderrBytes === 0 &&
      error.result.timing.spawnedAtMs >= error.result.timing.startedAtMs &&
      error.result.timing.endedAtMs >= error.result.timing.spawnedAtMs,
  );
  assert.equal(spawnCalls, 0);
  assert.equal(closeCalls, 1);
  assert.equal(await exists(marker), false);
  assert.deepEqual(registry.snapshot(), { children: 0, closeables: 0 });
});

test("runBounded reports spawn errors after removing the failed child", async (t) => {
  const parent = await mkdtemp(join(tmpdir(), "pi-process-spawn-error-"));
  t.after(() => rm(parent, { force: true, recursive: true }));
  const registry = new ProcessRegistry();

  await assert.rejects(
    runBounded({
      registry,
      command: join(parent, "missing-executable"),
      cwd: parent,
      env: {},
    }),
    (error) =>
      error instanceof ProcessSpawnError &&
      error.code === "ERR_PROCESS_SPAWN" &&
      error.cause?.code === "ENOENT" &&
      error.result.exitCode === null &&
      error.result.signal === null &&
      error.result.stdout === "" &&
      error.result.stderr === "" &&
      error.result.stdoutBytes === 0 &&
      error.result.stderrBytes === 0 &&
      error.result.timing.spawnedAtMs >= error.result.timing.startedAtMs &&
      error.result.timing.endedAtMs >= error.result.timing.spawnedAtMs,
  );
  assert.deepEqual(registry.snapshot(), { children: 0, closeables: 0 });
});

test(
  "runBounded closes its private registry when the process-group leader exits first",
  { skip: process.platform === "win32", timeout: 10_000 },
  async (t) => {
    const parent = await mkdtemp(join(tmpdir(), "pi-process-leader-exits-first-"));
    t.after(() => rm(parent, { force: true, recursive: true }));
    const observedPids = new Set();
    t.after(() => {
      for (const pid of observedPids) forceKill(pid);
    });

    const result = await runBounded({
      command: process.execPath,
      args: [processTreeFixture, "leader-exits-first"],
      cwd: parent,
      env: {},
      timeoutMs: 5_000,
    });
    const ready = parseJsonLines(result.stdout).find((record) => record.type === "tree-ready");
    assert.ok(ready, `fixture never crossed its ready barrier: ${result.stderr}`);
    observedPids.add(ready.childPid);
    observedPids.add(ready.grandchildPid);

    assert.equal(result.exitCode, 0);
    assert.equal(processIsAlive(ready.childPid), false, "child survived normal-return cleanup");
    assert.equal(processIsAlive(ready.grandchildPid), false, "grandchild survived normal-return cleanup");
  },
);

test("runBounded reports a typed timeout only after the child exits", async (t) => {
  const parent = await mkdtemp(join(tmpdir(), "pi-process-timeout-"));
  t.after(() => rm(parent, { force: true, recursive: true }));
  const registry = new ProcessRegistry();
  t.after(() => registry.closeAll("test cleanup"));

  await assert.rejects(
    runBounded({
      registry,
      command: process.execPath,
      args: ["--input-type=module", "--eval", "setTimeout(() => {}, 250);"],
      cwd: parent,
      env: {},
      timeoutMs: 25,
    }),
    (error) =>
      error instanceof ProcessTimeoutError &&
      error.code === "ERR_PROCESS_TIMEOUT" &&
      error.timeoutMs === 25 &&
      error.result.signal !== null,
  );
  assert.deepEqual(registry.snapshot(), { children: 0, closeables: 0 });
});

test("runBounded timeout removes the ready child and grandchild before rejecting", { timeout: 10_000 }, async (t) => {
  const parent = await mkdtemp(join(tmpdir(), "pi-process-tree-timeout-"));
  t.after(() => rm(parent, { force: true, recursive: true }));
  const registry = new ProcessRegistry();
  t.after(() => registry.closeAll("test cleanup"));
  const observedPids = new Set();
  t.after(() => {
    for (const pid of observedPids) forceKill(pid);
  });

  let timeoutError;
  try {
    await runBounded({
      registry,
      command: process.execPath,
      args: [processTreeFixture],
      cwd: parent,
      env: {},
      timeoutMs: 2_000,
    });
  } catch (error) {
    timeoutError = error;
  }

  assert.ok(timeoutError instanceof ProcessTimeoutError);
  const records = parseJsonLines(timeoutError.result.stdout);
  const ready = records.find((record) => record.type === "tree-ready");
  assert.ok(ready, `fixture never crossed its ready barrier: ${timeoutError.result.stderr}`);
  observedPids.add(ready.childPid);
  observedPids.add(ready.grandchildPid);
  assert.equal(processIsAlive(ready.childPid), false, "child survived timeout cleanup");
  assert.equal(processIsAlive(ready.grandchildPid), false, "grandchild survived timeout cleanup");
  assert.deepEqual(registry.snapshot(), { children: 0, closeables: 0 });
});

test("runBounded cancellation removes the ready child and grandchild before rejecting", { timeout: 10_000 }, async (t) => {
  const parent = await mkdtemp(join(tmpdir(), "pi-process-tree-cancel-"));
  t.after(() => rm(parent, { force: true, recursive: true }));
  const registry = new ProcessRegistry();
  t.after(() => registry.closeAll("test cleanup"));
  const controller = new AbortController();
  const observedPids = new Set();
  t.after(() => {
    for (const pid of observedPids) forceKill(pid);
  });
  let ready;

  await assert.rejects(
    runBounded({
      registry,
      command: process.execPath,
      args: [processTreeFixture],
      cwd: parent,
      env: {},
      signal: controller.signal,
      timeoutMs: 1_000,
      onStdout: observeJsonLines((record) => {
        if (record.type !== "tree-ready") return;
        ready = record;
        observedPids.add(record.childPid);
        observedPids.add(record.grandchildPid);
        controller.abort(new Error("fixture crossed cancellation barrier"));
      }),
    }),
    (error) =>
      error instanceof ProcessCancelledError &&
      error.code === "ERR_PROCESS_CANCELLED" &&
      error.result.timing.endedAtMs >= error.result.timing.spawnedAtMs,
  );

  assert.ok(ready, "fixture never crossed its ready barrier");
  assert.equal(processIsAlive(ready.childPid), false, "child survived cancellation cleanup");
  assert.equal(processIsAlive(ready.grandchildPid), false, "grandchild survived cancellation cleanup");
  assert.deepEqual(registry.snapshot(), { children: 0, closeables: 0 });
});

test("ProcessRegistry explicit close removes a ready process tree and stays idempotent", { timeout: 10_000 }, async (t) => {
  const parent = await mkdtemp(join(tmpdir(), "pi-process-tree-close-"));
  t.after(() => rm(parent, { force: true, recursive: true }));
  const registry = new ProcessRegistry();
  t.after(() => registry.closeAll("test cleanup"));
  const child = registry.spawn({
    command: process.execPath,
    args: [processTreeFixture],
    cwd: parent,
    env: {},
  });
  const readyBarrier = Promise.withResolvers();
  child.stdout.on("data", observeJsonLines((record) => {
    if (record.type === "tree-ready") readyBarrier.resolve(record);
  }));
  child.once("error", readyBarrier.reject);
  const ready = await readyBarrier.promise;
  t.after(() => {
    forceKill(ready.childPid);
    forceKill(ready.grandchildPid);
  });

  await Promise.all([
    registry.closeAll("first close"),
    registry.closeAll("concurrent close"),
  ]);
  await registry.closeAll("repeated close");

  assert.equal(processIsAlive(ready.childPid), false, "child survived explicit close");
  assert.equal(processIsAlive(ready.grandchildPid), false, "grandchild survived explicit close");
  assert.deepEqual(registry.snapshot(), { children: 0, closeables: 0 });
});

test("ProcessRegistry closes a loopback listener exactly once across concurrent and repeated cleanup", async (t) => {
  const registry = new ProcessRegistry();
  const server = createServer((_request, response) => response.end("fixture"));
  const port = await listenLoopback(server);
  t.after(async () => {
    server.closeAllConnections();
    if (server.listening) await new Promise((resolvePromise) => server.close(resolvePromise));
  });
  let closeCalls = 0;
  const originalClose = server.close.bind(server);
  server.close = (callback) => {
    closeCalls += 1;
    return originalClose(callback);
  };
  registry.registerCloseable(server);
  registry.registerCloseable(server);
  assert.deepEqual(registry.snapshot(), { children: 0, closeables: 1 });

  await Promise.all([
    registry.closeAll("first close"),
    registry.closeAll("concurrent close"),
  ]);
  await registry.closeAll("repeated close");

  assert.equal(closeCalls, 1);
  assert.deepEqual(registry.snapshot(), { children: 0, closeables: 0 });
  await assertPortClosed(port);
});

test("ProcessRegistry publishes one shared close promise before reentrant cleanup", async () => {
  const registry = new ProcessRegistry();
  let closeCalls = 0;
  let reentrantClose;
  registry.registerCloseable({
    close() {
      closeCalls += 1;
      reentrantClose = registry.closeAll("reentrant close");
    },
  });

  const outerClose = registry.closeAll("outer close");
  assert.equal(reentrantClose, outerClose);
  await outerClose;
  assert.equal(closeCalls, 1);
  assert.deepEqual(registry.snapshot(), { children: 0, closeables: 0 });
});

test("ProcessRegistry drains a listener registered while close is in progress", async (t) => {
  const registry = new ProcessRegistry();
  const entered = Promise.withResolvers();
  const release = Promise.withResolvers();
  registry.registerCloseable(async () => {
    entered.resolve();
    await release.promise;
  });

  const closePromise = registry.closeAll("barrier close");
  await entered.promise;
  const server = createServer((_request, response) => response.end("fixture"));
  const port = await listenLoopback(server);
  t.after(async () => {
    server.closeAllConnections();
    if (server.listening) await new Promise((resolvePromise) => server.close(resolvePromise));
  });
  let closeCalls = 0;
  const originalClose = server.close.bind(server);
  server.close = (callback) => {
    closeCalls += 1;
    return originalClose(callback);
  };
  registry.registerCloseable(server);
  release.resolve();

  await closePromise;
  assert.equal(closeCalls, 1);
  assert.deepEqual(registry.snapshot(), { children: 0, closeables: 0 });
  await assertPortClosed(port);
});

test("ProcessRegistry rejects spawn during close before the command can run", async (t) => {
  const parent = await mkdtemp(join(tmpdir(), "pi-process-spawn-during-close-"));
  t.after(() => rm(parent, { force: true, recursive: true }));
  const marker = join(parent, "spawned.txt");
  const registry = new ProcessRegistry();
  const entered = Promise.withResolvers();
  const release = Promise.withResolvers();
  registry.registerCloseable(async () => {
    entered.resolve();
    await release.promise;
  });

  const closePromise = registry.closeAll("barrier close");
  await entered.promise;
  assert.throws(
    () =>
      registry.spawn({
        command: process.execPath,
        args: [
          "--input-type=module",
          "--eval",
          `await import("node:fs/promises").then(({ writeFile }) => writeFile(${JSON.stringify(marker)}, "spawned"));`,
        ],
        cwd: parent,
        env: {},
      }),
    /already closing/u,
  );
  release.resolve();
  await closePromise;
  assert.equal(await exists(marker), false);
  assert.deepEqual(registry.snapshot(), { children: 0, closeables: 0 });
});

test("ProcessRegistry retries a failed listener close, closes it, and reports the first error", async (t) => {
  const registry = new ProcessRegistry();
  const server = createServer((_request, response) => response.end("fixture"));
  const port = await listenLoopback(server);
  t.after(async () => {
    server.closeAllConnections();
    if (server.listening) await new Promise((resolvePromise) => server.close(resolvePromise));
  });
  const firstError = new Error("first listener close failed");
  const originalClose = server.close.bind(server);
  let closeCalls = 0;
  const closeable = {
    close(callback) {
      closeCalls += 1;
      if (closeCalls === 1) callback(firstError);
      else originalClose(callback);
    },
  };
  registry.registerCloseable(closeable);

  const error = await registry.closeAll("listener cleanup").then(
    () => undefined,
    (caught) => caught,
  );
  assert.ok(error instanceof AggregateError);
  assert.equal(error.errors.includes(firstError), true);
  assert.equal(closeCalls, 2);
  assert.deepEqual(registry.snapshot(), { children: 0, closeables: 0 });
  await assertPortClosed(port);
});

test("ProcessRegistry keeps a persistently failing closeable owned after bounded fallback", async () => {
  const registry = new ProcessRegistry();
  let failedCloseCalls = 0;
  let successfulCloseCalls = 0;
  registry.registerCloseable({
    close() {
      failedCloseCalls += 1;
      throw new Error("fixture close failed");
    },
  });
  registry.registerCloseable({
    async close() {
      successfulCloseCalls += 1;
    },
  });

  const results = await Promise.allSettled([
    registry.closeAll("first close"),
    registry.closeAll("concurrent close"),
  ]);
  assert.equal(results[0].status, "rejected");
  assert.equal(results[1].status, "rejected");
  assert.ok(results[0].reason instanceof AggregateError);
  assert.equal(results[0].reason, results[1].reason);
  assert.equal(results[0].reason.errors.length, 2);
  assert.ok(results[0].reason.errors.every((error) => /fixture close failed/u.test(error.message)));
  await assert.rejects(registry.closeAll("repeated close"), (error) => error === results[0].reason);
  assert.equal(failedCloseCalls, 2);
  assert.equal(successfulCloseCalls, 1);
  assert.deepEqual(registry.snapshot(), { children: 0, closeables: 1 });
});

test("runBounded preserves typed timeout reporting when another resource cleanup fails", async (t) => {
  const parent = await mkdtemp(join(tmpdir(), "pi-process-timeout-cleanup-error-"));
  t.after(() => rm(parent, { force: true, recursive: true }));
  const registry = new ProcessRegistry();
  let failedCloseCalls = 0;
  let successfulCloseCalls = 0;
  registry.registerCloseable(() => {
    failedCloseCalls += 1;
    throw new Error("fixture cleanup failure");
  });
  registry.registerCloseable(async () => {
    successfulCloseCalls += 1;
  });

  await assert.rejects(
    runBounded({
      registry,
      command: process.execPath,
      args: ["--input-type=module", "--eval", "setTimeout(() => {}, 250);"],
      cwd: parent,
      env: {},
      timeoutMs: 25,
    }),
    (error) =>
      error instanceof ProcessTimeoutError &&
      error.cleanupErrors.length === 2 &&
      error.cleanupErrors.every((cleanupError) => /fixture cleanup failure/u.test(cleanupError.message)),
  );
  assert.equal(failedCloseCalls, 2);
  assert.equal(successfulCloseCalls, 1);
  assert.deepEqual(registry.snapshot(), { children: 0, closeables: 1 });
});

test("runBounded rejects a child that closes before its input driver completes", async (t) => {
  const parent = await mkdtemp(join(tmpdir(), "pi-process-input-close-"));
  t.after(() => rm(parent, { force: true, recursive: true }));

  await assert.rejects(
    runBounded({
      command: process.execPath,
      args: ["--input-type=module", "--eval", "process.exit(0);"],
      cwd: parent,
      env: {},
      timeoutMs: 1_000,
      drive: () => new Promise(() => {}),
    }),
    (error) =>
      error instanceof ProcessInputError &&
      /closed before the input driver completed/u.test(error.cause?.message ?? ""),
  );
});

test("runBounded keeps an input completion that settles from child close", async (t) => {
  const parent = await mkdtemp(join(tmpdir(), "pi-process-input-close-complete-"));
  t.after(() => rm(parent, { force: true, recursive: true }));

  const result = await runBounded({
    command: process.execPath,
    args: ["--input-type=module", "--eval", "process.exit(0);"],
    cwd: parent,
    env: {},
    timeoutMs: 1_000,
    drive: (child) => new Promise((resolve) => child.once("close", resolve)),
  });
  assert.deepEqual(
    { exitCode: result.exitCode, signal: result.signal },
    { exitCode: 0, signal: null },
  );
});
