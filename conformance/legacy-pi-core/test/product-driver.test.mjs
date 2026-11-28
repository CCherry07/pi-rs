import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { execFile } from "node:child_process";
import {
  chmod,
  lstat,
  mkdir,
  mkdtemp,
  readFile,
  readdir,
  realpath,
  rm,
  symlink,
  writeFile,
} from "node:fs/promises";
import { tmpdir } from "node:os";
import { basename, dirname, join, relative } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";

import { sha256File } from "../drivers/artifacts.mjs";
import { createLegacyDriver } from "../drivers/legacy.mjs";
import {
  ProductDriverError,
  runProductScenario,
} from "../drivers/product.mjs";
import { ProcessRegistry } from "../drivers/process-registry.mjs";
import { readCellReceipt } from "../drivers/receipt.mjs";
import {
  RunModeError,
  captureOracle,
  runBaseline,
  runFormal,
} from "../drivers/run.mjs";
import { createRustNodeDriver } from "../drivers/rust-node.mjs";
import { createRustStandaloneDriver } from "../drivers/rust-standalone.mjs";

const execFileAsync = promisify(execFile);
const ORACLE_COMMIT = "2126569de40d5595dd3f41f7af126001f04c1de0";
const RUST_COMMIT = "1234567890abcdef1234567890abcdef12345678";
const MANIFEST_HASH = "10".repeat(32);
const CURRENT_PLATFORM = process.platform === "darwin"
  ? "macos"
  : process.platform === "win32"
    ? "windows"
    : "linux";
const PRODUCT_DRIVER_PATH = fileURLToPath(new URL("../drivers/run.mjs", import.meta.url));

function sha256(value) {
  return createHash("sha256").update(value).digest("hex");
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

async function writeExecutable(path, contents) {
  await mkdir(dirname(path), { recursive: true });
  await writeFile(path, contents);
  if (process.platform !== "win32") await chmod(path, 0o755);
}

function fakeProductSource(endpoint, direct = false) {
  const source = `
import { writeFileSync } from "node:fs";

const chunks = [];
for await (const chunk of process.stdin) chunks.push(chunk);
if (process.env.SPAWN_SENTINEL) writeFileSync(process.env.SPAWN_SENTINEL, ${JSON.stringify(endpoint)});
const report = {
  endpoint: ${JSON.stringify(endpoint)},
  argv: process.argv.slice(2),
  cwd: process.cwd(),
  stdin: Buffer.concat(chunks).toString("base64"),
  env: {
    path: process.env.PATH ?? null,
    marker: process.env.TEST_MARKER ?? null,
    binding: process.env.PI_RS_NATIVE_BINDING ?? null,
    fakeCredentialPresent: process.env.FAKE_API_KEY !== undefined,
    semanticValue: process.env.SEMANTIC_VALUE ?? null,
    volatileValue: process.env.VOLATILE_VALUE ?? null,
  },
};
const behavior = process.env.FIXTURE_BEHAVIOR;
if (behavior === "truncate") {
  process.stdout.write("x".repeat(512));
} else {
  process.stdout.write(JSON.stringify(report) + "\\n");
}
if (behavior === "nonzero") {
  process.stderr.write("fixture nonzero\\n");
  process.exitCode = 7;
}
if (behavior === "timeout") setInterval(() => {}, 60_000);
`;
  if (!direct) return source;
  return `#!${process.execPath}\n${source}`;
}

async function prepareProductTree(root) {
  const repositoryRoot = join(root, "repository");
  const legacyDir = join(root, "legacy");
  const rustCliPath = join(repositoryRoot, "target", "debug", "pi-fixture");
  const nodeCliPath = join(repositoryRoot, "packages", "pi", "dist", "bin", "pi.js");
  const nativeBindingPath = join(repositoryRoot, "target", "debug", "pi-fixture.node");
  const legacyCliPath = join(
    legacyDir,
    "packages",
    "coding-agent",
    "dist",
    "bundle",
    "cli.js",
  );
  const fixturePath = join(
    repositoryRoot,
    "conformance",
    "legacy-pi-core",
    "fixtures",
    "provider.mjs",
  );
  const driverPath = join(
    repositoryRoot,
    "conformance",
    "legacy-pi-core",
    "drivers",
    "product.mjs",
  );

  await Promise.all([
    writeExecutable(rustCliPath, fakeProductSource("rust-standalone", true)),
    writeExecutable(nodeCliPath, fakeProductSource("rust-node")),
    writeExecutable(legacyCliPath, fakeProductSource("legacy-node")),
    mkdir(dirname(nativeBindingPath), { recursive: true }).then(async () => {
      await writeFile(nativeBindingPath, "fixture native binding\n");
      if (process.platform !== "win32") await chmod(nativeBindingPath, 0o644);
    }),
    mkdir(dirname(fixturePath), { recursive: true }).then(() =>
      writeFile(fixturePath, "export const fixture = 'provider';\n")),
    mkdir(dirname(driverPath), { recursive: true }).then(() =>
      writeFile(driverPath, "export const driver = 'product';\n")),
  ]);

  const [rustCliSha256, nodeCliSha256, nativeBindingSha256, fixtureSha256, driverSha256] =
    await Promise.all([
      sha256File(rustCliPath),
      sha256File(nodeCliPath),
      sha256File(nativeBindingPath),
      sha256File(fixturePath),
      sha256File(driverPath),
    ]);
  const artifacts = {
    repositoryRoot,
    legacyDir,
    rustCli: { path: rustCliPath, sha256: rustCliSha256 },
    nodeCli: { path: nodeCliPath, sha256: nodeCliSha256 },
    nativeBinding: { path: nativeBindingPath, sha256: nativeBindingSha256 },
    rust: { commit: RUST_COMMIT, dirty: false },
    legacy: {
      commit: ORACLE_COMMIT,
      dirty: false,
      expectedCommit: ORACLE_COMMIT,
      matchesExpectedCommit: true,
    },
  };
  const drivers = {
    "legacy-node": await createLegacyDriver({ legacyDir }),
    "rust-standalone": await createRustStandaloneDriver({
      repositoryRoot,
      rustCli: artifacts.rustCli,
    }),
    "rust-node": await createRustNodeDriver({
      repositoryRoot,
      nodeCli: artifacts.nodeCli,
      nativeBinding: artifacts.nativeBinding,
    }),
  };
  return {
    repositoryRoot,
    legacyDir,
    rustCliPath,
    nodeCliPath,
    nativeBindingPath,
    legacyCliPath,
    artifacts,
    drivers,
    fixtureHashes: [{
      name: "conformance/legacy-pi-core/fixtures/provider.mjs",
      sha256: fixtureSha256,
    }],
    driverHashes: [{
      name: "conformance/legacy-pi-core/drivers/product.mjs",
      sha256: driverSha256,
    }],
  };
}

async function withTemporaryProducts(callback) {
  const root = await mkdtemp(join(await realpath(tmpdir()), "pi-core-product-driver-"));
  try {
    const tree = await prepareProductTree(root);
    return await callback({ root, ...tree });
  } finally {
    await rm(root, { recursive: true, force: true });
  }
}

function dualCell(endpoint, overrides = {}) {
  return {
    scenarioId: "C02-01",
    variantId: "text-stream",
    endpoint,
    platform: CURRENT_PLATFORM,
    acceptanceKind: "dual",
    ...overrides,
  };
}

function scenarioFor(cell, overrides = {}) {
  const environment = {
    TEST_MARKER: "scenario-marker",
    FAKE_API_KEY: "fake-credential-must-stay-in-child-env",
    SEMANTIC_VALUE: "shared-value",
    ...overrides.environment,
  };
  return {
    cell,
    mode: "json",
    arguments: ["--fixture-flag", "safe"],
    environment,
    stdin: Buffer.from("fixture stdin\n"),
    timeoutMs: 1_000,
    maxOutputBytes: 64 * 1024,
    normalizers: [],
    normalizerContext: {},
    comparisonContract: { contract: "shared semantic value" },
    regressionReference: "conformance/legacy-pi-core/test/product-driver.test.mjs",
    project(result) {
      const parsed = JSON.parse(result.stdout.trim());
      return {
        value: parsed.env.semanticValue,
        volatile: parsed.env.volatileValue,
      };
    },
    ...overrides,
    environment,
  };
}

function runOptions({ root, tree, runName, cases, requiredCells }) {
  return {
    runId: runName,
    runDirectory: join(root, runName),
    sandboxRoot: join(root, `${runName}-sandboxes`),
    cases,
    drivers: tree.drivers,
    requiredCells,
    artifacts: tree.artifacts,
    manifestSha256: MANIFEST_HASH,
    fixtureHashes: tree.fixtureHashes,
    driverHashes: tree.driverHashes,
  };
}

async function createReviewedOracle({
  root,
  tree,
  value = "shared-value",
  semantic,
  normalizers = [],
  normalizerContext = {},
  path = "C02-01/current/legacy.json",
}) {
  const baselineRoot = join(root, "baselines");
  const oraclePath = join(baselineRoot, ...path.split("/"));
  const capture = {
    schemaVersion: 1,
    kind: "legacy-pi-core-oracle-capture",
    captureRunId: "reviewed-oracle-run",
    manifestSha256: MANIFEST_HASH,
    fixtureHashes: tree.fixtureHashes,
    driverHashes: tree.driverHashes,
    legacy: {
      commit: ORACLE_COMMIT,
      dirty: false,
    },
    captures: [{
      cell: dualCell("legacy-node"),
      mode: "json",
      protocol: "ndjson",
      presentation: "json",
      normalizers,
      normalizerContext,
      semantic: semantic ?? { value, volatile: null },
    }],
  };
  await mkdir(dirname(oraclePath), { recursive: true });
  await writeFile(oraclePath, `${JSON.stringify(capture, null, 2)}\n`);
  return {
    baselineRoot,
    oracle: {
      root: baselineRoot,
      path,
      sha256: await sha256File(oraclePath),
    },
    oraclePath,
    capture,
  };
}

async function listFiles(root) {
  const files = [];
  async function visit(path) {
    for (const entry of await readdir(path, { withFileTypes: true })) {
      const child = join(path, entry.name);
      if (entry.isDirectory()) await visit(child);
      else files.push(relative(root, child).split("\\").join("/"));
    }
  }
  if (await pathExists(root)) await visit(root);
  return files.sort();
}

function assertDeepFrozen(value) {
  if (value === null || typeof value !== "object") return;
  assert.equal(Object.isFrozen(value), true);
  for (const child of Object.values(value)) assertDeepFrozen(child);
}

test("concrete product drivers use explicit artifacts and preserve mode identity", async (t) => {
  await withTemporaryProducts(async ({ root, drivers, nativeBindingPath }) => {
    const previousBinding = process.env.PI_RS_NATIVE_BINDING;
    process.env.PI_RS_NATIVE_BINDING = join(root, "stale-global-binding.node");
    try {
      const modeCases = [
        {
          mode: "print",
          flags: ["--print"],
          protocol: "text",
          presentation: "print",
        },
        {
          mode: "json",
          flags: ["--mode", "json"],
          protocol: "ndjson",
          presentation: "json",
        },
        {
          mode: "rpc",
          flags: ["--mode", "rpc"],
          protocol: "jsonl-rpc",
          presentation: "rpc",
        },
      ];
      const driverCases = [
        {
          endpoint: "legacy-node",
          driver: drivers["legacy-node"],
          argvPrefix: ["<node>", "packages/coding-agent/dist/bundle/cli.js"],
          expectedBinding: null,
        },
        {
          endpoint: "rust-standalone",
          driver: drivers["rust-standalone"],
          argvPrefix: ["<rust-cli>"],
          expectedBinding: null,
        },
        {
          endpoint: "rust-node",
          driver: drivers["rust-node"],
          argvPrefix: ["<node>", "packages/pi/dist/bin/pi.js"],
          expectedBinding: nativeBindingPath,
        },
      ];

      for (const driverCase of driverCases) {
        for (const modeCase of modeCases) {
          await t.test(`${driverCase.endpoint} ${modeCase.mode}`, async () => {
            const sandboxRoot = join(root, `sandbox-${driverCase.endpoint}-${modeCase.mode}`);
            const { createScenarioSandbox } = await import("../drivers/sandbox.mjs");
            const originalSandbox = await createScenarioSandbox({
              root: sandboxRoot,
              cellKey: `${driverCase.endpoint}/${modeCase.mode}`,
            });
            const sandbox = Object.freeze({
              ...originalSandbox,
              env: Object.freeze({
                ...originalSandbox.env,
                PATH: join(root, "poison-path-with-no-products"),
              }),
            });
            const registry = new ProcessRegistry();
            try {
              const scenario = scenarioFor(dualCell(driverCase.endpoint), {
                mode: modeCase.mode,
              });
              const result = await runProductScenario(
                driverCase.driver,
                scenario,
                sandbox,
                registry,
              );
              const report = JSON.parse(result.stdout.trim());
              assert.deepEqual(report.argv, [...modeCase.flags, "--fixture-flag", "safe"]);
              assert.equal(report.cwd, sandbox.cwd);
              assert.equal(report.stdin, Buffer.from("fixture stdin\n").toString("base64"));
              assert.equal(report.endpoint, driverCase.endpoint);
              assert.equal(report.env.path, join(root, "poison-path-with-no-products"));
              assert.equal(report.env.marker, "scenario-marker");
              assert.equal(report.env.fakeCredentialPresent, true);
              assert.equal(report.env.binding, driverCase.expectedBinding);
              assert.equal(result.endpoint, driverCase.endpoint);
              assert.equal(result.mode, modeCase.mode);
              assert.equal(result.protocol, modeCase.protocol);
              assert.equal(result.presentation, modeCase.presentation);
              assert.deepEqual(
                result.argv,
                [...driverCase.argvPrefix, ...modeCase.flags, "--fixture-flag", "safe"],
              );
              assert.equal(result.cwd, "scenario-cwd");
              assert.deepEqual(result.outcome, {
                status: "exited",
                exitCode: 0,
                signal: null,
              });
              assert.equal(registry.snapshot().children, 0);
              assert.equal(JSON.stringify(result).includes("fake-credential-must-stay-in-child-env"), false);
              assert.equal(JSON.stringify({ ...result, stdout: "", stderr: "" }).includes(root), false);
              assertDeepFrozen(result);
            } finally {
              await registry.closeAll("test complete");
              await originalSandbox.dispose();
              await rm(sandboxRoot, { recursive: true, force: true });
            }
          });
        }
      }
    } finally {
      if (previousBinding === undefined) delete process.env.PI_RS_NATIVE_BINDING;
      else process.env.PI_RS_NATIVE_BINDING = previousBinding;
    }
  });
});

test("product execution rejects mode ambiguity, unsupported transports, and owned environment overrides before spawn", async (t) => {
  await withTemporaryProducts(async ({ root, drivers }) => {
    const { createScenarioSandbox } = await import("../drivers/sandbox.mjs");
    const sandbox = await createScenarioSandbox({
      root: join(root, "rejection-sandbox"),
      cellKey: "rejections",
    });
    try {
      const cases = [
        {
          name: "contradictory print flag",
          driver: drivers["rust-standalone"],
          scenario: scenarioFor(dualCell("rust-standalone"), {
            arguments: ["--mode", "rpc"],
          }),
          code: "ERR_PRODUCT_MODE_ARGUMENT",
        },
        {
          name: "inline contradictory mode",
          driver: drivers["rust-standalone"],
          scenario: scenarioFor(dualCell("rust-standalone"), {
            arguments: ["--mode=json"],
          }),
          code: "ERR_PRODUCT_MODE_ARGUMENT",
        },
        {
          name: "TUI without a PTY",
          driver: drivers["legacy-node"],
          scenario: scenarioFor(dualCell("legacy-node"), { mode: "tui" }),
          code: "ERR_PRODUCT_TRANSPORT",
        },
        {
          name: "endpoint mismatch",
          driver: drivers["legacy-node"],
          scenario: scenarioFor(dualCell("rust-node")),
          code: "ERR_PRODUCT_ENDPOINT",
        },
        {
          name: "platform mismatch",
          driver: drivers["legacy-node"],
          scenario: scenarioFor(dualCell("legacy-node", {
            platform: CURRENT_PLATFORM === "linux" ? "macos" : "linux",
          })),
          code: "ERR_PRODUCT_PLATFORM",
        },
        {
          name: "ACP is not rerouted",
          driver: drivers["rust-node"],
          scenario: scenarioFor(dualCell("rust-acp", { acceptanceKind: "product-divergence" })),
          code: "ERR_PRODUCT_ENDPOINT",
        },
        {
          name: "PATH override",
          driver: drivers["rust-standalone"],
          scenario: scenarioFor(dualCell("rust-standalone"), {
            environment: { PATH: "/poison" },
          }),
          code: "ERR_PRODUCT_ENVIRONMENT",
        },
        {
          name: "NODE_OPTIONS override",
          driver: drivers["rust-node"],
          scenario: scenarioFor(dualCell("rust-node"), {
            environment: { NODE_OPTIONS: "--require=bad" },
          }),
          code: "ERR_PRODUCT_ENVIRONMENT",
        },
        {
          name: "native binding override",
          driver: drivers["rust-node"],
          scenario: scenarioFor(dualCell("rust-node"), {
            environment: { PI_RS_NATIVE_BINDING: "/stale.node" },
          }),
          code: "ERR_PRODUCT_ENVIRONMENT",
        },
      ];

      for (const entry of cases) {
        await t.test(entry.name, async () => {
          const sentinel = join(root, `spawned-${entry.name.replaceAll(" ", "-")}`);
          entry.scenario.environment = {
            ...entry.scenario.environment,
            SPAWN_SENTINEL: sentinel,
          };
          const registry = new ProcessRegistry();
          await assert.rejects(
            runProductScenario(entry.driver, entry.scenario, sandbox, registry),
            (error) => error instanceof ProductDriverError && error.code === entry.code,
          );
          assert.equal(await pathExists(sentinel), false);
          assert.deepEqual(registry.snapshot(), { children: 0, closeables: 0 });
          await registry.closeAll("rejected before spawn");
        });
      }
    } finally {
      await sandbox.dispose();
    }
  });
});

test("product results retain nonzero, timeout, and truncation evidence with registry cleanup", async (t) => {
  await withTemporaryProducts(async ({ root, drivers }) => {
    const { createScenarioSandbox } = await import("../drivers/sandbox.mjs");
    const cases = [
      {
        name: "nonzero",
        behavior: "nonzero",
        maxOutputBytes: 64 * 1024,
        assertResult(result) {
          assert.deepEqual(result.outcome, { status: "exited", exitCode: 7, signal: null });
          assert.match(result.stderr, /fixture nonzero/);
        },
      },
      {
        name: "timeout",
        behavior: "timeout",
        timeoutMs: 250,
        maxOutputBytes: 64 * 1024,
        assertResult(result) {
          assert.equal(result.outcome.status, "timeout");
          assert.equal(result.stdoutTruncated, false);
          assert.match(result.stdout, /rust-standalone/);
        },
      },
      {
        name: "truncation",
        behavior: "truncate",
        maxOutputBytes: 17,
        assertResult(result) {
          assert.deepEqual(result.outcome, { status: "exited", exitCode: 0, signal: null });
          assert.equal(result.stdout, "x".repeat(17));
          assert.equal(result.stdoutBytes, 512);
          assert.equal(result.stdoutTruncated, true);
        },
      },
    ];

    for (const entry of cases) {
      await t.test(entry.name, async () => {
        const sandbox = await createScenarioSandbox({
          root: join(root, `evidence-${entry.name}`),
          cellKey: entry.name,
        });
        const registry = new ProcessRegistry();
        try {
          const result = await runProductScenario(
            drivers["rust-standalone"],
            scenarioFor(dualCell("rust-standalone"), {
              timeoutMs: entry.timeoutMs ?? 1_000,
              maxOutputBytes: entry.maxOutputBytes,
              environment: { FIXTURE_BEHAVIOR: entry.behavior },
            }),
            sandbox,
            registry,
          );
          entry.assertResult(result);
          assert.equal(registry.snapshot().children, 0);
        } finally {
          await registry.closeAll("evidence test complete");
          await sandbox.dispose();
        }
      });
    }
  });
});

test("driver factories reject bare, escaping, symlinked, and hash-mismatched artifacts", async (t) => {
  await withTemporaryProducts(async ({ root, repositoryRoot, rustCliPath, artifacts }) => {
    await t.test("bare path", async () => {
      await assert.rejects(
        createRustStandaloneDriver({
          repositoryRoot,
          rustCli: { path: "pi-fixture", sha256: artifacts.rustCli.sha256 },
        }),
        (error) => error instanceof ProductDriverError && error.code === "ERR_PRODUCT_PATH",
      );
    });

    await t.test("escaping path", async () => {
      const outside = join(root, "outside");
      await writeExecutable(outside, fakeProductSource("rust-standalone", true));
      await assert.rejects(
        createRustStandaloneDriver({
          repositoryRoot,
          rustCli: { path: outside, sha256: await sha256File(outside) },
        }),
        (error) => error instanceof ProductDriverError && error.code === "ERR_PRODUCT_PATH",
      );
    });

    await t.test("symlink alias", async (t_) => {
      if (process.platform === "win32") {
        t_.skip("symlink creation is privilege-dependent on Windows");
        return;
      }
      const alias = join(repositoryRoot, "target", "debug", "pi-link");
      await symlink(rustCliPath, alias);
      await assert.rejects(
        createRustStandaloneDriver({
          repositoryRoot,
          rustCli: { path: alias, sha256: artifacts.rustCli.sha256 },
        }),
        (error) => error instanceof ProductDriverError && error.code === "ERR_PRODUCT_PATH",
      );
    });

    await t.test("hash mismatch", async () => {
      await assert.rejects(
        createRustStandaloneDriver({
          repositoryRoot,
          rustCli: { path: rustCliPath, sha256: "ff".repeat(32) },
        }),
        (error) => error instanceof ProductDriverError && error.code === "ERR_PRODUCT_INTEGRITY",
      );
    });
  });
});

test("baseline mode reads one hash-bound reviewed capture, runs only Rust, and publishes R", async () => {
  await withTemporaryProducts(async ({ root, ...tree }) => {
    const reviewed = await createReviewedOracle({ root, tree });
    const baselineSentinel = join(reviewed.baselineRoot, "sentinel.txt");
    await writeFile(baselineSentinel, "baseline sentinel\n");
    const beforeFiles = await listFiles(reviewed.baselineRoot);
    const beforeOracle = await readFile(reviewed.oraclePath);
    const beforeSentinel = await readFile(baselineSentinel);
    const legacySentinel = join(root, "legacy-must-not-start");
    const standaloneSentinel = join(root, "standalone-started");
    const nodeSentinel = join(root, "node-started");
    const standalone = scenarioFor(dualCell("rust-standalone"), {
      environment: { SPAWN_SENTINEL: standaloneSentinel },
    });
    const node = scenarioFor(dualCell("rust-node"), {
      environment: { SPAWN_SENTINEL: nodeSentinel },
    });
    const legacy = scenarioFor(dualCell("legacy-node"), {
      environment: { SPAWN_SENTINEL: legacySentinel },
    });
    const options = {
      ...runOptions({
        root,
        tree,
        runName: "baseline-run",
        cases: [{ scenarios: [standalone, node] }],
        requiredCells: [standalone.cell, node.cell],
      }),
      oracle: reviewed.oracle,
    };
    options.drivers = { ...tree.drivers, "legacy-node": tree.drivers["legacy-node"] };
    void legacy;

    const result = await runBaseline(options);
    assert.equal(result.mode, "baseline");
    assert.deepEqual(result.cells.map(({ state }) => state), ["R", "R"]);
    assert.equal(result.cells.every(({ state }) => ["R", "Failed", "Blocked"].includes(state)), true);
    assert.equal(await pathExists(legacySentinel), false);
    assert.equal(await pathExists(standaloneSentinel), true);
    assert.equal(await pathExists(nodeSentinel), true);
    assert.deepEqual(await listFiles(reviewed.baselineRoot), beforeFiles);
    assert.deepEqual(await readFile(reviewed.oraclePath), beforeOracle);
    assert.deepEqual(await readFile(baselineSentinel), beforeSentinel);
    assert.equal(await pathExists(options.sandboxRoot), false);

    const index = JSON.parse(await readFile(join(options.runDirectory, "index.json"), "utf8"));
    assert.equal(index.counts.byState.R, 2);
    assert.equal(index.counts.byState.D, 0);
    const receipt = await readCellReceipt({
      runDirectory: options.runDirectory,
      path: index.receipts[0].path,
    });
    assert.equal(receipt.mode, "baseline");
    assert.equal(receipt.state, "R");
    assert.equal(receipt.evidence.semantic.some(({ kind }) => kind === "baseline-reference"), true);
    assert.equal(receipt.evidence.raw.every(({ endpoint }) => endpoint !== "legacy-node"), true);
    assert.equal(
      receipt.evidence.raw.some(({ path }) => path.startsWith("semantic/")),
      false,
    );
    assert.equal(
      receipt.evidence.semantic.some(({ path }) => path.startsWith("raw/")),
      false,
    );
    const persisted = await readFile(join(options.runDirectory, index.receipts[0].path), "utf8");
    assert.equal(persisted.includes(tree.repositoryRoot), false);
    assert.equal(persisted.includes(tree.legacyDir), false);
  });
});

test("baseline mismatch is Failed, preserves differences, and never fabricates Legacy evidence or D", async () => {
  await withTemporaryProducts(async ({ root, ...tree }) => {
    const reviewed = await createReviewedOracle({ root, tree, value: "oracle-value" });
    const candidate = scenarioFor(dualCell("rust-standalone"), {
      environment: { SEMANTIC_VALUE: "candidate-value" },
    });
    const options = {
      ...runOptions({
        root,
        tree,
        runName: "baseline-mismatch",
        cases: [{ scenarios: [candidate] }],
        requiredCells: [candidate.cell],
      }),
      oracle: reviewed.oracle,
    };

    const result = await runBaseline(options);
    assert.deepEqual(result.cells.map(({ state }) => state), ["Failed"]);
    assert.equal(result.cells[0].comparison.equal, false);
    assert.deepEqual(result.cells[0].comparison.differences, [{
      path: "/value",
      kind: "unequal",
      oracle: "oracle-value",
      candidate: "candidate-value",
    }]);
    assert.equal(await pathExists(join(options.runDirectory, "index.json")), false);
    const files = await listFiles(options.runDirectory);
    assert.equal(files.some((path) => path.startsWith("raw/")), true);
    assert.equal(files.some((path) => path.startsWith("semantic/")), true);
    assert.equal(files.some((path) => path.startsWith("receipts/")), false);
    const rawEvidence = await Promise.all(
      files
        .filter((path) => path.startsWith("raw/"))
        .map((path) => readFile(join(options.runDirectory, ...path.split("/")), "utf8")),
    );
    assert.equal(rawEvidence.some((contents) => contents.includes('"state": "D"')), false);
    assert.equal(rawEvidence.some((contents) => contents.includes('"endpoint": "legacy-node"')), false);
  });
});

test("baseline applies only declared normalizers before semantic comparison", async () => {
  await withTemporaryProducts(async ({ root, ...tree }) => {
    const oracleTimestamp = "2026-11-28T10:00:00Z";
    const candidateTimestamp = "2026-11-28T11:00:00Z";
    const reviewed = await createReviewedOracle({
      root,
      tree,
      semantic: { value: "shared-value", volatile: "<timestamp:1>" },
      normalizers: ["timestamps"],
      normalizerContext: {
        replacements: {
          timestamps: [{ source: oracleTimestamp, placeholder: "<timestamp:1>" }],
        },
      },
    });
    const candidate = scenarioFor(dualCell("rust-standalone"), {
      environment: { VOLATILE_VALUE: candidateTimestamp },
      normalizers: ["timestamps"],
      normalizerContext: {
        replacements: {
          timestamps: [{ source: candidateTimestamp, placeholder: "<timestamp:1>" }],
        },
      },
    });
    const options = {
      ...runOptions({
        root,
        tree,
        runName: "baseline-normalized",
        cases: [{ scenarios: [candidate] }],
        requiredCells: [candidate.cell],
      }),
      oracle: reviewed.oracle,
    };
    const result = await runBaseline(options);
    assert.deepEqual(result.cells.map(({ state }) => state), ["R"]);

    const undeclared = {
      ...candidate,
      normalizers: ["unreviewed-normalizer"],
      environment: { ...candidate.environment, SPAWN_SENTINEL: join(root, "must-not-spawn") },
    };
    await assert.rejects(
      runBaseline({
        ...runOptions({
          root,
          tree,
          runName: "baseline-unknown-normalizer",
          cases: [{ scenarios: [undeclared] }],
          requiredCells: [undeclared.cell],
        }),
        oracle: reviewed.oracle,
      }),
      /unknown normalizer/i,
    );
    assert.equal(await pathExists(join(root, "must-not-spawn")), false);
  });
});

test("capture mode launches only pinned Legacy and writes run-local O evidence", async () => {
  await withTemporaryProducts(async ({ root, ...tree }) => {
    const legacySentinel = join(root, "capture-legacy");
    const rustSentinel = join(root, "capture-rust-must-not-start");
    const legacy = scenarioFor(dualCell("legacy-node"), {
      environment: { SPAWN_SENTINEL: legacySentinel },
    });
    const unusedRust = scenarioFor(dualCell("rust-standalone"), {
      environment: { SPAWN_SENTINEL: rustSentinel },
    });
    void unusedRust;
    const options = runOptions({
      root,
      tree,
      runName: "capture-run",
      cases: [{ scenarios: [legacy] }],
      requiredCells: [legacy.cell],
    });
    const result = await captureOracle(options);
    assert.equal(result.mode, "capture");
    assert.deepEqual(result.cells.map(({ state }) => state), ["O"]);
    assert.equal(await pathExists(legacySentinel), true);
    assert.equal(await pathExists(rustSentinel), false);
    assert.equal(result.oracleCapture.path.startsWith("semantic/"), true);
    assert.equal(await pathExists(join(options.runDirectory, result.oracleCapture.path)), true);
    assert.equal(await pathExists(options.sandboxRoot), false);
    const capture = JSON.parse(
      await readFile(join(options.runDirectory, result.oracleCapture.path), "utf8"),
    );
    assert.equal(capture.kind, "legacy-pi-core-oracle-capture");
    assert.equal(capture.legacy.commit, ORACLE_COMMIT);
    assert.equal(capture.legacy.dirty, false);
    assert.deepEqual(capture.fixtureHashes, tree.fixtureHashes);
    assert.deepEqual(capture.driverHashes, tree.driverHashes);
    assert.equal(capture.manifestSha256, MANIFEST_HASH);
    const index = JSON.parse(await readFile(join(options.runDirectory, "index.json"), "utf8"));
    assert.equal(index.counts.byState.O, 1);
    assert.equal(index.counts.byState.D, 0);
  });
});

test("formal mode executes fresh Legacy and all selected Rust endpoints before issuing D", async () => {
  await withTemporaryProducts(async ({ root, ...tree }) => {
    const sentinels = Object.fromEntries(
      ["legacy-node", "rust-standalone", "rust-node"].map((endpoint) => [
        endpoint,
        join(root, `formal-${endpoint}`),
      ]),
    );
    const scenarios = ["legacy-node", "rust-standalone", "rust-node"].map((endpoint) =>
      scenarioFor(dualCell(endpoint), {
        environment: { SPAWN_SENTINEL: sentinels[endpoint] },
      }));
    const options = runOptions({
      root,
      tree,
      runName: "formal-run",
      cases: [{ scenarios }],
      requiredCells: scenarios.map(({ cell }) => cell),
    });
    const result = await runFormal(options);
    assert.deepEqual(result.cells.map(({ state }) => state), ["D", "D", "D"]);
    for (const sentinel of Object.values(sentinels)) assert.equal(await pathExists(sentinel), true);
    const index = JSON.parse(await readFile(join(options.runDirectory, "index.json"), "utf8"));
    assert.equal(index.counts.byState.D, 3);
    assert.equal(index.counts.byState.Failed, 0);
    assert.equal(index.counts.byState.Blocked, 0);
    for (const indexed of index.receipts) {
      const receipt = await readCellReceipt({
        runDirectory: options.runDirectory,
        path: indexed.path,
      });
      assert.deepEqual(
        [...new Set(receipt.evidence.raw.map(({ endpoint }) => endpoint))].sort(),
        ["legacy-node", "rust-node", "rust-standalone"],
      );
      const identities = new Set(receipt.evidence.raw.map(({ path }) => path));
      assert.equal(identities.size, receipt.evidence.raw.length);
    }
  });
});

test("formal mismatch writes only Failed receipts and preserves current-run differences", async () => {
  await withTemporaryProducts(async ({ root, ...tree }) => {
    const legacy = scenarioFor(dualCell("legacy-node"));
    const standalone = scenarioFor(dualCell("rust-standalone"));
    const node = scenarioFor(dualCell("rust-node"), {
      environment: { SEMANTIC_VALUE: "different-rust-node-value" },
    });
    const scenarios = [legacy, standalone, node];
    const options = runOptions({
      root,
      tree,
      runName: "formal-mismatch",
      cases: [{ scenarios }],
      requiredCells: scenarios.map(({ cell }) => cell),
    });
    const result = await runFormal(options);
    assert.deepEqual(result.cells.map(({ state }) => state), ["Failed", "Failed", "Failed"]);
    const nodeComparison = result.cells.find(({ cell }) => cell.endpoint === "rust-node").comparison;
    assert.equal(nodeComparison.equal, false);
    assert.deepEqual(nodeComparison.differences, [{
      path: "/value",
      kind: "unequal",
      oracle: "shared-value",
      candidate: "different-rust-node-value",
    }]);
    const index = JSON.parse(await readFile(join(options.runDirectory, "index.json"), "utf8"));
    assert.equal(index.counts.byState.D, 0);
    assert.equal(index.counts.byState.Failed, 3);
    for (const receipt of index.receipts) assert.equal(receipt.state, "Failed");
  });
});

test("formal mode rejects prior captures, checked-in oracles, foreign run data, duplicates, and extras before spawn", async (t) => {
  await withTemporaryProducts(async ({ root, ...tree }) => {
    function freshOptions(name) {
      const sentinel = join(root, `${name}-must-not-spawn`);
      const scenarios = ["legacy-node", "rust-standalone"].map((endpoint) =>
        scenarioFor(dualCell(endpoint), {
          environment: { SPAWN_SENTINEL: sentinel },
        }));
      return {
        sentinel,
        options: runOptions({
          root,
          tree,
          runName: name,
          cases: [{ scenarios }],
          requiredCells: scenarios.map(({ cell }) => cell),
        }),
      };
    }

    const cases = [
      {
        name: "prior capture result",
        mutate(options) {
          options.oracleCapture = { runId: "older-run", semantic: {} };
        },
      },
      {
        name: "checked-in oracle path",
        mutate(options) {
          options.oracle = { root: join(root, "baselines"), path: "legacy.json", sha256: "00".repeat(32) };
        },
      },
      {
        name: "foreign run directory",
        async mutate(options) {
          await mkdir(options.runDirectory, { recursive: true });
          await mkdir(join(options.runDirectory, "raw"));
          await writeFile(join(options.runDirectory, "raw", "stale.bin"), "stale");
        },
      },
      {
        name: "duplicate scenario",
        mutate(options) {
          options.cases[0].scenarios.push(options.cases[0].scenarios[1]);
        },
      },
      {
        name: "extra required cell",
        mutate(options) {
          options.requiredCells.push(dualCell("rust-node"));
        },
      },
      {
        name: "duplicate required cell",
        mutate(options) {
          options.requiredCells.push({ ...options.requiredCells[0] });
        },
      },
    ];

    for (const entry of cases) {
      await t.test(entry.name, async () => {
        const { options, sentinel } = freshOptions(`reject-${entry.name.replaceAll(" ", "-")}`);
        await entry.mutate(options);
        await assert.rejects(
          runFormal(options),
          (error) => error instanceof RunModeError,
        );
        assert.equal(await pathExists(sentinel), false);
      });
    }
  });
});

test("baseline capture paths fail closed on traversal, symlinks, tampering, malformed data, and output overlap", async (t) => {
  await withTemporaryProducts(async ({ root, ...tree }) => {
    const reviewed = await createReviewedOracle({ root, tree });

    async function rejectedBaseline(name, oracle, configure = () => {}) {
      const sentinel = join(root, `${name}-must-not-spawn`);
      const scenario = scenarioFor(dualCell("rust-standalone"), {
        environment: { SPAWN_SENTINEL: sentinel },
      });
      const options = {
        ...runOptions({
          root,
          tree,
          runName: `invalid-${name}`,
          cases: [{ scenarios: [scenario] }],
          requiredCells: [scenario.cell],
        }),
        oracle,
      };
      configure(options);
      await assert.rejects(runBaseline(options), (error) => error instanceof RunModeError);
      assert.equal(await pathExists(sentinel), false);
    }

    await t.test("traversal", () =>
      rejectedBaseline("traversal", { ...reviewed.oracle, path: "../legacy.json" }));

    await t.test("tampered hash", () =>
      rejectedBaseline("tampered", { ...reviewed.oracle, sha256: "ff".repeat(32) }));

    await t.test("malformed capture", async () => {
      const malformedPath = join(reviewed.baselineRoot, "malformed.json");
      await writeFile(malformedPath, "{ malformed\n");
      await rejectedBaseline("malformed", {
        root: reviewed.baselineRoot,
        path: "malformed.json",
        sha256: await sha256File(malformedPath),
      });
    });

    await t.test("symlink capture", async (t_) => {
      if (process.platform === "win32") {
        t_.skip("symlink creation is privilege-dependent on Windows");
        return;
      }
      const alias = join(reviewed.baselineRoot, "alias.json");
      await symlink(reviewed.oraclePath, alias);
      await rejectedBaseline("symlink", {
        root: reviewed.baselineRoot,
        path: "alias.json",
        sha256: reviewed.oracle.sha256,
      });
    });

    await t.test("baseline-output overlap", () =>
      rejectedBaseline("overlap", reviewed.oracle, (options) => {
        options.runDirectory = join(reviewed.baselineRoot, "generated-run");
      }));
  });
});

test("run modes reject platform, cell, and source-provenance violations before process execution", async (t) => {
  await withTemporaryProducts(async ({ root, ...tree }) => {
    const cases = [
      {
        name: "unsupported platform",
        mode: "formal",
        prepare() {
          const legacy = scenarioFor(dualCell("legacy-node", { platform: "unsupported" }));
          const rust = scenarioFor(dualCell("rust-standalone", { platform: "unsupported" }));
          return { scenarios: [legacy, rust], requiredCells: [legacy.cell, rust.cell] };
        },
      },
      {
        name: "ACP formal cell",
        mode: "formal",
        prepare() {
          const legacy = scenarioFor(dualCell("legacy-node"));
          const acp = scenarioFor(dualCell("rust-acp", { acceptanceKind: "product-divergence" }));
          return { scenarios: [legacy, acp], requiredCells: [legacy.cell, acp.cell] };
        },
      },
      {
        name: "dirty Legacy capture",
        mode: "capture",
        prepare() {
          const legacy = scenarioFor(dualCell("legacy-node"));
          return { scenarios: [legacy], requiredCells: [legacy.cell] };
        },
        mutate(options) {
          options.artifacts = {
            ...options.artifacts,
            legacy: { ...options.artifacts.legacy, dirty: true },
          };
        },
      },
      {
        name: "dirty Rust formal",
        mode: "formal",
        prepare() {
          const legacy = scenarioFor(dualCell("legacy-node"));
          const rust = scenarioFor(dualCell("rust-standalone"));
          return { scenarios: [legacy, rust], requiredCells: [legacy.cell, rust.cell] };
        },
        mutate(options) {
          options.artifacts = {
            ...options.artifacts,
            rust: { ...options.artifacts.rust, dirty: true },
          };
        },
      },
    ];

    for (const entry of cases) {
      await t.test(entry.name, async () => {
        const { scenarios, requiredCells } = entry.prepare();
        const sentinel = join(root, `${entry.name.replaceAll(" ", "-")}-must-not-spawn`);
        for (const scenario of scenarios) {
          scenario.environment = { ...scenario.environment, SPAWN_SENTINEL: sentinel };
        }
        const options = runOptions({
          root,
          tree,
          runName: `invalid-${entry.name.replaceAll(" ", "-")}`,
          cases: [{ scenarios }],
          requiredCells,
        });
        entry.mutate?.(options);
        await assert.rejects(
          entry.mode === "capture" ? captureOracle(options) : runFormal(options),
          (error) => error instanceof RunModeError,
        );
        assert.equal(await pathExists(sentinel), false);
      });
    }
  });
});

test("run.mjs parses approved modes and fails missing prerequisites or unknown arguments safely", async () => {
  await withTemporaryProducts(async ({ root, legacyDir }) => {
    const receiptDirectory = join(root, "cli-receipts");
    const manifestPath = join(root, "manifest.json");
    await writeFile(manifestPath, "{}\n");
    const secret = "cli-secret-marker-must-not-appear";
    const capture = await execFileAsync(
      process.execPath,
      [
        PRODUCT_DRIVER_PATH,
        "capture",
        "--manifest",
        manifestPath,
        "--legacy-dir",
        legacyDir,
        "--scenario",
        "C02-01",
        "--receipt-dir",
        receiptDirectory,
      ],
      {
        env: {
          ...process.env,
          PI_RS_NATIVE_BINDING: secret,
        },
        encoding: "utf8",
      },
    ).catch((error) => error);
    assert.notEqual(capture.code, 0);
    const captureOutput = `${capture.stdout ?? ""}${capture.stderr ?? ""}`;
    assert.match(captureOutput, /Blocked|prerequisite/i);
    assert.equal(captureOutput.includes(secret), false);

    const unknown = await execFileAsync(
      process.execPath,
      [PRODUCT_DRIVER_PATH, "baseline", "--unknown-option"],
      { encoding: "utf8" },
    ).catch((error) => error);
    assert.notEqual(unknown.code, 0);
    assert.match(`${unknown.stdout ?? ""}${unknown.stderr ?? ""}`, /unknown argument/i);
  });
});

test("mode results are immutable snapshots and never alias caller-owned inputs", async () => {
  await withTemporaryProducts(async ({ root, ...tree }) => {
    const reviewed = await createReviewedOracle({ root, tree });
    const arguments_ = ["--fixture-flag", "safe"];
    const environment = { SEMANTIC_VALUE: "shared-value" };
    const scenario = scenarioFor(dualCell("rust-standalone"), {
      arguments: arguments_,
      environment,
    });
    const options = {
      ...runOptions({
        root,
        tree,
        runName: "immutable-result",
        cases: [{ scenarios: [scenario] }],
        requiredCells: [scenario.cell],
      }),
      oracle: reviewed.oracle,
    };
    const result = await runBaseline(options);
    arguments_.push("mutated");
    environment.SEMANTIC_VALUE = "mutated";
    options.requiredCells[0].variantId = "mutated";
    assert.equal(JSON.stringify(result).includes("mutated"), false);
    assertDeepFrozen(result);
  });
});
