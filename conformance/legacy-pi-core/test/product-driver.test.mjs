import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { execFile } from "node:child_process";
import {
  chmod,
  cp,
  lstat,
  mkdir,
  mkdtemp,
  readFile,
  readdir,
  realpath,
  rename,
  rm,
  symlink,
  writeFile,
} from "node:fs/promises";
import { tmpdir } from "node:os";
import { basename, dirname, join, relative, resolve } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";

import { resolveArtifacts, sha256File } from "../drivers/artifacts.mjs";
import { createLegacyDriver } from "../drivers/legacy.mjs";
import {
  createProductDriver,
  getProductResultEvidence,
  ProductDriverError,
  PRODUCT_MODE_DESCRIPTORS,
  runProductScenario,
  verifyProductDriverIdentity,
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
import { createScenarioSandbox } from "../drivers/sandbox.mjs";

const execFileAsync = promisify(execFile);
const ORACLE_COMMIT = "2126569de40d5595dd3f41f7af126001f04c1de0";
const CURRENT_PLATFORM = process.platform === "darwin"
  ? "macos"
  : process.platform === "win32"
    ? "windows"
    : "linux";
const PRODUCT_DRIVER_PATH = fileURLToPath(new URL("../drivers/run.mjs", import.meta.url));
const PRODUCT_MODULE_URL = new URL("../drivers/product.mjs", import.meta.url).href;
const LEGACY_DRIVER_MODULE_URL = new URL("../drivers/legacy.mjs", import.meta.url).href;
const RUST_STANDALONE_DRIVER_MODULE_URL = new URL("../drivers/rust-standalone.mjs", import.meta.url).href;
const RUST_NODE_DRIVER_MODULE_URL = new URL("../drivers/rust-node.mjs", import.meta.url).href;
const SANDBOX_MODULE_URL = new URL("../drivers/sandbox.mjs", import.meta.url).href;
const PROCESS_REGISTRY_MODULE_URL = new URL("../drivers/process-registry.mjs", import.meta.url).href;
const SOURCE_ROOT = fileURLToPath(new URL("../../..", import.meta.url));
const SOURCE_LEGACY_ROOT = join(SOURCE_ROOT, "legacy", "pi");
const TEST_SCENARIO_ID = "C05-02";
const TEST_VARIANTS = Object.freeze([
  "models-json-custom-routing",
  "environment-fake-credentials",
]);
const TEST_NORMALIZERS = Object.freeze([
  "generated-uuids",
  "timestamps",
  "loopback-ports",
]);
const TEST_FIXTURE_PATH = "conformance/legacy-pi-core/fixtures/provider-protocols.mjs";
const TEST_PROJECTOR_PATH = `conformance/legacy-pi-core/scenarios/${TEST_SCENARIO_ID}.mjs`;
const TEST_DIVERGENCE_FIXTURE_PATH = "conformance/legacy-pi-core/fixtures/release-artifacts.mjs";
const TEST_DIVERGENCE_DRIVER_PATH = "conformance/legacy-pi-core/drivers/release.mjs";
const TEST_DIVERGENCE_PROJECTOR_PATH = "conformance/legacy-pi-core/scenarios/C12-01.mjs";
const TEST_DRIVER_PATHS = Object.freeze([
  "conformance/legacy-pi-core/drivers/legacy.mjs",
  "conformance/legacy-pi-core/drivers/product.mjs",
  "conformance/legacy-pi-core/drivers/run.mjs",
  "conformance/legacy-pi-core/drivers/rust-node.mjs",
  "conformance/legacy-pi-core/drivers/rust-standalone.mjs",
  TEST_PROJECTOR_PATH,
]);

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

async function withEnvironment(values, callback) {
  const previous = Object.fromEntries(Object.keys(values).map((key) => [key, process.env[key]]));
  try {
    for (const [key, value] of Object.entries(values)) {
      if (value === undefined) delete process.env[key];
      else process.env[key] = value;
    }
    return await callback();
  } finally {
    for (const [key, value] of Object.entries(previous)) {
      if (value === undefined) delete process.env[key];
      else process.env[key] = value;
    }
  }
}

async function writeExecutable(path, contents) {
  await mkdir(dirname(path), { recursive: true });
  await writeFile(path, contents);
  if (process.platform !== "win32") await chmod(path, 0o755);
}

async function replaceWithSameBytes(target, replacement, backup) {
  const [contents, status] = await Promise.all([readFile(target), lstat(target)]);
  await writeFile(replacement, contents);
  if (process.platform !== "win32") await chmod(replacement, status.mode & 0o777);
  await rename(target, backup);
  await rename(replacement, target);
  return async () => {
    await rm(target, { force: true });
    await rename(backup, target);
  };
}

async function writeSameByteReplacement(target, replacement) {
  const [contents, status] = await Promise.all([readFile(target), lstat(target)]);
  await writeFile(replacement, contents);
  if (process.platform !== "win32") await chmod(replacement, status.mode & 0o777);
}

async function runGit(root, arguments_) {
  return execFileAsync("git", ["-C", root, ...arguments_], {
    env: {
      ...process.env,
      GIT_CONFIG_GLOBAL: "/dev/null",
      GIT_CONFIG_NOSYSTEM: "1",
    },
    encoding: "utf8",
  });
}

function fakeProductSource(endpoint, direct = false) {
  const source = `
import { writeFileSync } from "node:fs";
import { createInterface } from "node:readline";

const behavior = process.env.FIXTURE_BEHAVIOR;
if (behavior?.startsWith("rpc-")) {
  let firstCompleted = false;
  let releaseFirst;
  const firstBarrier = new Promise((resolve) => { releaseFirst = resolve; });
  const lines = createInterface({ input: process.stdin });
  const pending = new Set();
  const respond = (command, success = true) => {
    process.stdout.write(JSON.stringify({
      type: "response",
      id: command.id,
      command: command.type,
      success,
    }) + "\\n");
  };
  const handle = async (command) => {
    if (behavior === "rpc-sequence" && command.id === "first") {
      process.stdout.write(JSON.stringify({ type: "barrier", state: "first-blocked" }) + "\\n");
      await firstBarrier;
      firstCompleted = true;
      respond(command);
      return;
    }
    if (behavior === "rpc-sequence" && command.id === "release-first") {
      releaseFirst();
      return;
    }
    if (behavior === "rpc-sequence" && command.id === "second") {
      respond(command, firstCompleted);
      if (!firstCompleted) releaseFirst();
      return;
    }
    if (behavior === "rpc-single-tick") {
      respond(command);
      process.stdout.write(JSON.stringify({ type: "tick" }) + "\\n");
      return;
    }
    if (behavior === "rpc-flood") {
      for (let index = 0; index < 64; index += 1) {
        process.stdout.write(JSON.stringify({ type: "noise", index, payload: "x".repeat(64) }) + "\\n");
      }
      respond(command);
      return;
    }
    if (behavior === "rpc-trailing-invalid") {
      respond(command);
      process.stdout.write("{invalid\\n");
      return;
    }
    if (behavior === "rpc-trailing-partial") {
      respond(command);
      process.stdout.write('{"type":"partial"');
      return;
    }
    if (behavior === "rpc-trailing-flood") {
      respond(command);
      for (let index = 0; index < 64; index += 1) {
        process.stdout.write(JSON.stringify({ type: "trailing-noise", index, payload: "x".repeat(64) }) + "\\n");
      }
      return;
    }
    respond(command);
  };
  await new Promise((resolve, reject) => {
    lines.on("line", (line) => {
      const task = handle(JSON.parse(line)).finally(() => pending.delete(task));
      pending.add(task);
    });
    lines.once("close", resolve);
    lines.once("error", reject);
  });
  await Promise.all(pending);
} else {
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
  if (behavior === "truncate") {
    process.stdout.write("x".repeat(512));
  } else if (behavior === "invalid-utf8") {
    process.stdout.write(Buffer.from([0xff, 0x00, 0x61]));
  } else if (behavior === "no-newline") {
    process.stdout.write(JSON.stringify(report));
  } else if (behavior === "short-output") {
    process.stdout.write("abcde");
  } else {
    process.stdout.write(JSON.stringify(report) + "\\n");
  }
  if (behavior === "nonzero") {
    process.stderr.write("fixture nonzero\\n");
    process.exitCode = 7;
  }
  if (behavior === "timeout") setInterval(() => {}, 60_000);
}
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
  const manifestPath = join(repositoryRoot, "conformance", "legacy-pi-core", "manifest.json");

  await mkdir(repositoryRoot, { recursive: true });
  await cp(
    join(SOURCE_ROOT, "conformance", "legacy-pi-core"),
    join(repositoryRoot, "conformance", "legacy-pi-core"),
    { recursive: true },
  );
  await mkdir(join(repositoryRoot, "conformance", "legacy-pi-core", "scenarios"), { recursive: true });
  await writeFile(
    join(repositoryRoot, ...TEST_PROJECTOR_PATH.split("/")),
    `
import { mkdir, readFile, readdir, rename, writeFile } from "node:fs/promises";
import { basename, dirname, join } from "node:path";

const platform = process.platform === "darwin" ? "macos" : process.platform === "win32" ? "windows" : "linux";

async function replaceConfiguredScenarioPath() {
  const target = process.env.TEST_SCENARIO_REPLACE_TARGET;
  const replacement = process.env.TEST_SCENARIO_REPLACEMENT;
  const backup = process.env.TEST_SCENARIO_REPLACE_BACKUP;
  if (target === undefined || replacement === undefined || backup === undefined) {
    throw new Error("scenario replacement paths are unavailable");
  }
  await rename(target, backup);
  await rename(replacement, target);
}

if (process.env.TEST_SCENARIO_REPLACE_DURING_IMPORT === "1") {
  delete process.env.TEST_SCENARIO_REPLACE_DURING_IMPORT;
  await replaceConfiguredScenarioPath();
}

export function semanticProjector(result) {
  const parsed = JSON.parse(result.stdout.trim());
  return { value: parsed.env.semanticValue, volatile: parsed.env.volatileValue };
}

export function constantProjector() {
  return { value: "caller-constant" };
}

export function throwingProjector() {
  throw new Error("verified scenario projector executed");
}

export function invalidValueProjector() {
  return { invalid: Symbol("verified-normalizer-failure") };
}

export async function replacingProjector(result) {
  if (result.endpoint === process.env.TEST_SCENARIO_REPLACE_ENDPOINT) {
    await replaceConfiguredScenarioPath();
  }
  return semanticProjector(result);
}

export const nonFunctionProjector = "not-a-function";

export async function invalidPrepare() {
  return { arguments: [42] };
}

export async function mutatingPrepare() {
  const target = process.env.TEST_PREPARE_MUTATION_TARGET;
  const source = process.env.TEST_PREPARE_MUTATION_SOURCE;
  if (target === undefined || source === undefined) throw new Error("prepare mutation paths are unavailable");
  await writeFile(target, await readFile(source));
}

export async function mutatingProjector(result) {
  if (result.endpoint === process.env.TEST_PROJECTOR_MUTATION_ENDPOINT) {
    const target = process.env.TEST_PROJECTOR_MUTATION_TARGET;
    if (target === undefined) throw new Error("projector mutation target is unavailable");
    await writeFile(target, (await readFile(target, "utf8")) + "\\n// verified projector mutation\\n");
  }
  return semanticProjector(result);
}

export async function publicationProjector(result) {
  if (result.endpoint === "rust-node") {
    const finalPath = process.env.TEST_PUBLICATION_FINAL;
    const action = process.env.TEST_PUBLICATION_ACTION;
    if (finalPath === undefined || action === undefined) throw new Error("publication injection is unavailable");
    const parent = dirname(finalPath);
    const prefix = "." + basename(finalPath) + ".stage-";
    const stagingName = (await readdir(parent)).find((entry) => entry.startsWith(prefix));
    if (stagingName !== undefined) {
      const staging = join(parent, stagingName);
      if (action === "receipt") {
        await mkdir(join(staging, "receipts"), { recursive: true });
        await writeFile(join(staging, "receipts", process.env.TEST_PUBLICATION_RECEIPT), "collision\\n");
      } else if (action === "index") {
        await writeFile(join(staging, "index.json"), "collision\\n");
      } else if (action === "final") {
        await mkdir(finalPath, { recursive: true });
        await writeFile(join(finalPath, "external-owner"), "external\\n");
      }
    }
  }
  return semanticProjector(result);
}

export const C05_02 = {
  oracle: {
    [platform]: {
      path: process.env.TEST_ORACLE_PATH,
      sha256: process.env.TEST_ORACLE_SHA256,
    },
  },
  createScenario({ cell }) {
    return {
      cell,
      mode: "json",
      arguments: [],
      environment: {
        SEMANTIC_VALUE: "shared-value",
        SPAWN_SENTINEL: process.env.TEST_RUST_SENTINEL,
      },
      timeoutMs: 1_000,
      maxOutputBytes: 64 * 1024,
      normalizers: ["generated-uuids", "timestamps", "loopback-ports"],
      normalizerContext: {},
      comparisonContract: { contract: "shared semantic value" },
      regressionReference: "conformance/legacy-pi-core/test/product-driver.test.mjs",
      projectorExport: "semanticProjector",
    };
  },
};
`,
  );
  await writeFile(
    join(repositoryRoot, ...TEST_FIXTURE_PATH.split("/")),
    "export const fixture = 'provider-protocols';\n",
  );
  await writeFile(
    join(repositoryRoot, ...TEST_DIVERGENCE_FIXTURE_PATH.split("/")),
    "export const fixture = 'release-artifacts';\n",
  );
  await writeFile(
    join(repositoryRoot, ...TEST_DIVERGENCE_DRIVER_PATH.split("/")),
    "export const driver = 'release';\n",
  );
  await writeFile(
    join(repositoryRoot, ...TEST_DIVERGENCE_PROJECTOR_PATH.split("/")),
    `
export function productDivergenceProjector(result) {
  const parsed = JSON.parse(result.stdout.trim());
  if (parsed.env.semanticValue === "missing-success") {
    return { endpoint: result.endpoint };
  }
  if (parsed.env.semanticValue === "regression-covered") {
    return {
      succeeded: false,
      regressionReference: "conformance/legacy-pi-core/test/product-driver.test.mjs",
      endpoint: result.endpoint,
    };
  }
  if (parsed.env.semanticValue === "regression-mismatch") {
    return {
      succeeded: false,
      regressionReference: "conformance/legacy-pi-core/test/product-driver.test.mjs#different",
      endpoint: result.endpoint,
    };
  }
  return {
    succeeded: parsed.env.semanticValue !== "semantic-failure",
    endpoint: result.endpoint,
  };
}

export async function sequencePrepare() {
  return {
    productExecutions: [
      { environment: { TEST_MARKER: "first-execution" } },
      { environment: { TEST_MARKER: "second-execution" } },
    ],
  };
}

export async function sequenceFirstNonzeroPrepare() {
  return {
    productExecutions: [
      { environment: { FIXTURE_BEHAVIOR: "nonzero" } },
      { environment: { TEST_MARKER: "must-not-start" } },
    ],
  };
}

export async function sequenceFirstTimeoutPrepare() {
  return {
    productExecutions: [
      { environment: { FIXTURE_BEHAVIOR: "timeout" }, timeoutMs: 50 },
      { environment: { TEST_MARKER: "must-not-start" } },
    ],
  };
}

export async function sequenceFirstTruncationPrepare() {
  return {
    productExecutions: [
      { environment: { FIXTURE_BEHAVIOR: "truncate" }, maxOutputBytes: 8 },
      { environment: { TEST_MARKER: "must-not-start" } },
    ],
  };
}

export function sequenceProductDivergenceProjector(result) {
  return {
    succeeded: true,
    markers: result.executions.map((execution) => JSON.parse(execution.stdout).env.marker),
  };
}

export function statusProductDivergenceProjector() {
  return { succeeded: true };
}
`,
  );
  await mkdir(join(repositoryRoot, "packages", "pi"), { recursive: true });
  await writeFile(join(repositoryRoot, "packages", "pi", ".gitkeep"), "");
  await execFileAsync("git", ["init", "--initial-branch=main", repositoryRoot], { encoding: "utf8" });
  await runGit(repositoryRoot, ["config", "user.name", "Pi Conformance"]);
  await runGit(repositoryRoot, ["config", "user.email", "pi-conformance@example.invalid"]);
  await runGit(repositoryRoot, ["add", "."]);
  await runGit(repositoryRoot, ["commit", "-m", "fixture repository"]);
  await writeFile(
    join(repositoryRoot, ".git", "info", "exclude"),
    "/target/\n/packages/pi/dist/\n",
    { flag: "a" },
  );

  await execFileAsync(
    "git",
    ["clone", "--shared", SOURCE_LEGACY_ROOT, legacyDir],
    { encoding: "utf8" },
  );
  await runGit(legacyDir, ["checkout", "--detach", ORACLE_COMMIT]);
  await writeFile(
    join(legacyDir, ".git", "info", "exclude"),
    "/packages/coding-agent/dist/\n",
    { flag: "a" },
  );

  await Promise.all([
    writeExecutable(rustCliPath, fakeProductSource("rust-standalone", true)),
    writeExecutable(nodeCliPath, fakeProductSource("rust-node")),
    writeExecutable(legacyCliPath, fakeProductSource("legacy-node")),
    mkdir(dirname(nativeBindingPath), { recursive: true }).then(async () => {
      await writeFile(nativeBindingPath, "fixture native binding\n");
      if (process.platform !== "win32") await chmod(nativeBindingPath, 0o644);
    }),
  ]);
  const artifacts = await resolveArtifacts({
    repositoryRoot,
    legacyDir,
    rustCli: rustCliPath,
    nodeCli: nodeCliPath,
    nativeBinding: nativeBindingPath,
    formal: true,
  });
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
    manifestPath,
    cliRunPath: join(repositoryRoot, "conformance", "legacy-pi-core", "drivers", "run.mjs"),
    manifestSha256: await sha256File(manifestPath),
    fixtureHashes: [{
      name: TEST_FIXTURE_PATH,
      sha256: await sha256File(join(repositoryRoot, ...TEST_FIXTURE_PATH.split("/"))),
    }],
    driverHashes: await Promise.all(TEST_DRIVER_PATHS.map(async (name) => ({
      name,
      sha256: await sha256File(join(repositoryRoot, ...name.split("/"))),
    }))),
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
    scenarioId: TEST_SCENARIO_ID,
    variantId: TEST_VARIANTS[0],
    endpoint,
    platform: CURRENT_PLATFORM,
    acceptanceKind: "dual",
    ...overrides,
  };
}

function productDivergenceCell(overrides = {}) {
  return {
    scenarioId: "C12-01",
    variantId: "standalone-host-selection",
    endpoint: "rust-standalone",
    platform: CURRENT_PLATFORM,
    acceptanceKind: "product-divergence",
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
    normalizers: [...TEST_NORMALIZERS],
    normalizerContext: {},
    comparisonContract: { contract: "shared semantic value" },
    regressionReference: "conformance/legacy-pi-core/test/product-driver.test.mjs",
    projectorReference: TEST_PROJECTOR_PATH,
    projectorExport: "semanticProjector",
    ...overrides,
    environment,
  };
}

function productDivergenceScenario(overrides = {}) {
  return {
    cell: productDivergenceCell(),
    mode: "json",
    arguments: [],
    environment: {
      SEMANTIC_VALUE: "complete",
      ...overrides.environment,
    },
    stdin: Buffer.alloc(0),
    timeoutMs: 1_000,
    maxOutputBytes: 64 * 1024,
    normalizers: ["temp-paths", "timestamps"],
    normalizerContext: {},
    comparisonContract: { contract: "standalone product divergence execution" },
    regressionReference: "conformance/legacy-pi-core/test/product-driver.test.mjs",
    divergenceReference: "docs/superpowers/specs/2026-11-28-legacy-pi-core-scenario-conformance-design.md#c12-packaging-and-host-selection",
    projectorReference: TEST_DIVERGENCE_PROJECTOR_PATH,
    projectorExport: "productDivergenceProjector",
    ...overrides,
    environment: {
      SEMANTIC_VALUE: "complete",
      ...overrides.environment,
    },
  };
}

async function hashesFor(repositoryRoot, names) {
  return Promise.all([...names].sort().map(async (name) => ({
    name,
    sha256: await sha256File(join(repositoryRoot, ...name.split("/"))),
  })));
}

function declarativeScenarioFor(cell, overrides = {}) {
  const scenario = scenarioFor(cell, overrides);
  delete scenario.project;
  scenario.projectorExport = overrides.projectorExport ?? "semanticProjector";
  if (overrides.prepareExport !== undefined) scenario.prepareExport = overrides.prepareExport;
  return scenario;
}

function completeBaselineScenarios(primary, companionOverrides = {}) {
  const companionEndpoint = primary.cell.endpoint === "rust-node"
    ? "rust-standalone"
    : "rust-node";
  const companion = scenarioFor(
    dualCell(companionEndpoint, {
      scenarioId: primary.cell.scenarioId,
      variantId: primary.cell.variantId,
      platform: primary.cell.platform,
      acceptanceKind: primary.cell.acceptanceKind,
    }),
    {
      mode: primary.mode,
      normalizers: [...primary.normalizers],
      normalizerContext: structuredClone(primary.normalizerContext),
      comparisonContract: structuredClone(primary.comparisonContract),
      projectorReference: primary.projectorReference,
      projectorExport: primary.projectorExport,
      ...(primary.prepareExport === undefined ? {} : { prepareExport: primary.prepareExport }),
      ...companionOverrides,
    },
  );
  return [primary, companion];
}

function runOptions({ root, tree, runName, cases, requiredCells }) {
  const selectedEndpoints = [...new Set(requiredCells.map(({ endpoint }) => endpoint))];
  return {
    runId: runName,
    runDirectory: join(root, runName),
    sandboxRoot: join(root, `${runName}-sandboxes`),
    cases,
    drivers: Object.fromEntries(selectedEndpoints.map((endpoint) => [endpoint, tree.drivers[endpoint]])),
    requiredCells,
    artifacts: tree.artifacts,
    manifestPath: tree.manifestPath,
    manifestSha256: tree.manifestSha256,
    fixtureHashes: tree.fixtureHashes,
    driverHashes: tree.driverHashes,
  };
}

async function createReviewedOracle({
  root,
  tree,
  value = "shared-value",
  semantic,
  normalizers = TEST_NORMALIZERS,
  normalizerContext = {},
  mode = "json",
  path = `${TEST_SCENARIO_ID}/current/legacy.json`,
  baselineRoot = join(root, "baselines"),
}) {
  const oraclePath = join(baselineRoot, ...path.split("/"));
  const capture = {
    schemaVersion: 1,
    kind: "legacy-pi-core-oracle-capture",
    captureRunId: "reviewed-oracle-run",
    manifestSha256: tree.manifestSha256,
    fixtureHashes: tree.fixtureHashes,
    driverHashes: tree.driverHashes,
    legacy: {
      commit: ORACLE_COMMIT,
      dirty: false,
    },
    captures: [{
      cell: dualCell("legacy-node"),
      mode,
      protocol: PRODUCT_MODE_DESCRIPTORS[mode].protocol,
      presentation: PRODUCT_MODE_DESCRIPTORS[mode].presentation,
      normalizers,
      normalizerContext,
      comparisonContract: { contract: "shared semantic value" },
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

async function runIdentityReplacementProbe({
  root,
  target,
  replacement,
  caseName,
  childSource,
}) {
  const hookPath = join(root, `${caseName}-open-hook.mjs`);
  const childPath = join(root, `${caseName}-probe.mjs`);
  const markerPath = join(root, `${caseName}-replacement-complete`);
  await writeFile(hookPath, `
import fs from "node:fs";
import { rename, writeFile } from "node:fs/promises";
import { syncBuiltinESMExports } from "node:module";
import { resolve } from "node:path";

const originalOpen = fs.promises.open;
const target = resolve(process.env.IDENTITY_TARGET);
const replacement = resolve(process.env.IDENTITY_REPLACEMENT);
const marker = resolve(process.env.IDENTITY_MARKER);
let targetOpenCount = 0;

fs.promises.open = async (path, ...arguments_) => {
  const handle = await originalOpen(path, ...arguments_);
  if (resolve(String(path)) !== target || ++targetOpenCount !== 2) return handle;
  return {
    stat: handle.stat.bind(handle),
    read: handle.read.bind(handle),
    readFile: handle.readFile.bind(handle),
    createReadStream: handle.createReadStream.bind(handle),
    async close() {
      await handle.close();
      await rename(replacement, target);
      await writeFile(marker, "replaced\\n");
    },
  };
};
syncBuiltinESMExports();
`);
  await writeFile(childPath, childSource);
  const child = await execFileAsync(
    process.execPath,
    ["--import", hookPath, childPath],
    {
      cwd: root,
      env: {
        ...process.env,
        PI_RS_NATIVE_BINDING: undefined,
        IDENTITY_TARGET: target,
        IDENTITY_REPLACEMENT: replacement,
        IDENTITY_MARKER: markerPath,
      },
      encoding: "utf8",
    },
  ).catch((error) => error);
  return { child, markerPath };
}

async function runPublicationFaultProbe({ root, tree, fault }) {
  const runDirectory = join(root, `publication-fault-${fault}`);
  const hookPath = join(root, `publication-fault-${fault}.hook.mjs`);
  const sentinel = join(root, `publication-fault-${fault}.ran`);
  await writeFile(hookPath, `
import fs from "node:fs";
import { syncBuiltinESMExports } from "node:module";
import { basename, dirname, join, resolve } from "node:path";

const fault = ${JSON.stringify(fault)};
const finalPath = resolve(${JSON.stringify(runDirectory)});
const parent = dirname(finalPath);
const stagePrefix = "." + basename(finalPath) + ".stage-";
const originalOpen = fs.promises.open.bind(fs.promises);
const originalRename = fs.promises.rename.bind(fs.promises);
const originalRm = fs.promises.rm.bind(fs.promises);
const originalUnlink = fs.promises.unlink.bind(fs.promises);
const originalMkdir = fs.promises.mkdir.bind(fs.promises);
const originalSymlink = fs.promises.symlink.bind(fs.promises);
const originalWriteFile = fs.promises.writeFile.bind(fs.promises);
let injected = false;
let renamed = false;

function isStage(path) {
  return dirname(path) === parent && basename(path).startsWith(stagePrefix);
}

fs.promises.open = async (path, ...arguments_) => {
  const resolved = resolve(String(path));
  if (!injected && isStage(resolved) && (fault === "stage-symlink" || fault === "stage-directory")) {
    injected = true;
    await originalRename(resolved, resolved + ".owned-away");
    if (fault === "stage-symlink") {
      const replacement = join(parent, "stage-symlink-replacement-" + process.pid);
      await originalMkdir(replacement, { recursive: true });
      await originalWriteFile(join(replacement, "external-owner"), "external\\n");
      await originalSymlink(replacement, resolved, process.platform === "win32" ? "junction" : "dir");
    } else {
      await originalMkdir(resolved);
      await originalWriteFile(join(resolved, "external-owner"), "external\\n");
    }
  }
  if (!injected && fault === "directory-open" && isStage(resolved)) {
    injected = true;
    const error = new Error("injected directory open failure");
    error.code = "EIO";
    throw error;
  }
  const handle = await originalOpen(path, ...arguments_);
  if (!injected && fault === "lock-close" && resolved.endsWith(".publish.lock")) {
    injected = true;
    const close = handle.close.bind(handle);
    handle.close = async () => {
      await close();
      const error = new Error("injected lock close failure");
      error.code = "EIO";
      throw error;
    };
  }
  if (!injected && fault === "stage-sync" && isStage(resolved)) {
    injected = true;
    const sync = handle.sync.bind(handle);
    handle.sync = async () => {
      await sync();
      const error = new Error("injected stage sync failure");
      error.code = "EIO";
      throw error;
    };
  }
  if (!injected && fault === "parent-sync" && renamed && resolved === parent) {
    injected = true;
    const sync = handle.sync.bind(handle);
    handle.sync = async () => {
      await sync();
      const error = new Error("injected parent sync failure");
      error.code = "EIO";
      throw error;
    };
  }
  return handle;
};

fs.promises.rename = async (source, destination) => {
  const resolvedSource = resolve(String(source));
  const resolvedDestination = resolve(String(destination));
  if (!injected && fault === "final-rename" && isStage(resolvedSource) && resolvedDestination === finalPath) {
    injected = true;
    const error = new Error("injected final rename failure");
    error.code = "EIO";
    throw error;
  }
  if (!injected && fault === "stage-remove" && isStage(resolvedSource) && resolvedDestination === finalPath) {
    const error = new Error("injected final rename failure");
    error.code = "EIO";
    throw error;
  }
  const result = await originalRename(source, destination);
  if (isStage(resolvedSource) && resolvedDestination === finalPath) renamed = true;
  return result;
};

fs.promises.unlink = async (path, ...arguments_) => {
  const result = await originalUnlink(path, ...arguments_);
  if (!injected && fault === "lock-unlink" && resolve(String(path)).endsWith(".publish.lock")) {
    injected = true;
    const error = new Error("injected lock unlink failure");
    error.code = "EIO";
    throw error;
  }
  return result;
};

fs.promises.rm = async (path, ...arguments_) => {
  const resolved = resolve(String(path));
  const result = await originalRm(path, ...arguments_);
  if (!injected && fault === "stage-remove" && isStage(resolved)) {
    injected = true;
    const error = new Error("injected stage removal failure");
    error.code = "EIO";
    throw error;
  }
  return result;
};

syncBuiltinESMExports();
`);
  const child = await execFileAsync(
    process.execPath,
    [
      "--import",
      hookPath,
      tree.cliRunPath,
      "formal",
      "--manifest",
      tree.manifestPath,
      "--legacy-dir",
      tree.legacyDir,
      "--rust-cli",
      tree.rustCliPath,
      "--node-cli",
      tree.nodeCliPath,
      "--native-binding",
      tree.nativeBindingPath,
      "--scenario",
      TEST_SCENARIO_ID,
      "--receipt-dir",
      runDirectory,
    ],
    {
      cwd: tree.repositoryRoot,
      env: {
        ...process.env,
        PI_RS_NATIVE_BINDING: undefined,
        TEST_RUST_SENTINEL: sentinel,
      },
      encoding: "utf8",
    },
  ).catch((error) => error);
  return { child, runDirectory, sentinel };
}

test("launch verification rejects pathname replacement after hashing", async (t) => {
  await withTemporaryProducts(async ({
    root,
    repositoryRoot,
    legacyDir,
    rustCliPath,
    nodeCliPath,
    nativeBindingPath,
    artifacts,
  }) => {
    const cases = [
      {
        name: "standalone executable",
        target: rustCliPath,
        replacement: join(root, "replacement-rust-cli"),
        replacementContents: fakeProductSource("replacement-standalone", true),
        createDriver: `await createRustStandaloneDriver({ repositoryRoot, rustCli: artifacts.rustCli })`,
        imports: `import { createRustStandaloneDriver } from ${JSON.stringify(RUST_STANDALONE_DRIVER_MODULE_URL)};`,
        endpoint: "rust-standalone",
      },
      {
        name: "Node script",
        target: nodeCliPath,
        replacement: join(root, "replacement-node-cli.mjs"),
        replacementContents: fakeProductSource("replacement-rust-node"),
        createDriver: `await createRustNodeDriver({ repositoryRoot, nodeCli: artifacts.nodeCli, nativeBinding: artifacts.nativeBinding })`,
        imports: `import { createRustNodeDriver } from ${JSON.stringify(RUST_NODE_DRIVER_MODULE_URL)};`,
        endpoint: "rust-node",
      },
      {
        name: "native binding",
        target: nativeBindingPath,
        replacement: join(root, "replacement-native-binding.node"),
        replacementContents: "replacement native binding\n",
        createDriver: `await createRustNodeDriver({ repositoryRoot, nodeCli: artifacts.nodeCli, nativeBinding: artifacts.nativeBinding })`,
        imports: `import { createRustNodeDriver } from ${JSON.stringify(RUST_NODE_DRIVER_MODULE_URL)};`,
        endpoint: "rust-node",
      },
    ];

    for (const entry of cases) {
      await t.test(entry.name, async () => {
        const originalContents = await readFile(entry.target);
        await writeExecutable(entry.replacement, entry.replacementContents);
        const childSource = `
import { readFile } from "node:fs/promises";
${entry.imports}
import { runProductScenario } from ${JSON.stringify(PRODUCT_MODULE_URL)};
import { ProcessRegistry } from ${JSON.stringify(PROCESS_REGISTRY_MODULE_URL)};
import { createScenarioSandbox } from ${JSON.stringify(SANDBOX_MODULE_URL)};

const repositoryRoot = ${JSON.stringify(repositoryRoot)};
const artifacts = ${JSON.stringify(artifacts)};
const driver = ${entry.createDriver};
const sandbox = await createScenarioSandbox({ root: ${JSON.stringify(join(root, `${entry.name}-sandbox`))}, cellKey: "identity" });
const registry = new ProcessRegistry();
try {
  await runProductScenario(driver, {
    cell: ${JSON.stringify(dualCell(entry.endpoint))},
    mode: "json",
    arguments: [],
    environment: {},
    timeoutMs: 1_000,
    maxOutputBytes: 8_192,
  }, sandbox, registry);
  process.stdout.write("UNEXPECTED_SUCCESS\\n");
} catch (error) {
  process.stdout.write(JSON.stringify({ name: error?.name, code: error?.code, message: error?.message }) + "\\n");
} finally {
  await registry.closeAll("identity probe complete").catch(() => {});
  await sandbox.dispose();
}
`;
        try {
          const { child, markerPath } = await runIdentityReplacementProbe({
            root,
            target: entry.target,
            replacement: entry.replacement,
            caseName: entry.name.replaceAll(" ", "-"),
            childSource,
          });
          assert.equal(child.code ?? 0, 0, `${child.stderr ?? ""}${child.stdout ?? ""}`);
          assert.equal(await pathExists(markerPath), true);
          assert.doesNotMatch(child.stdout, /UNEXPECTED_SUCCESS/u);
          assert.match(child.stdout, /ERR_PRODUCT_(?:INTEGRITY|PATH)/u);
        } finally {
          await writeExecutable(entry.target, originalContents);
        }
      });
    }

    await t.test("explicit Node runtime seam", async () => {
      const runtimePath = join(repositoryRoot, "tools", "node-runtime");
      const replacement = join(root, "replacement-node-runtime");
      await mkdir(dirname(runtimePath), { recursive: true });
      await writeExecutable(runtimePath, await readFile(process.execPath));
      await writeExecutable(replacement, fakeProductSource("replacement-runtime", true));
      const runtime = { path: runtimePath, sha256: await sha256File(runtimePath) };
      const childSource = `
import { createProductDriver, runProductScenario } from ${JSON.stringify(PRODUCT_MODULE_URL)};
import { ProcessRegistry } from ${JSON.stringify(PROCESS_REGISTRY_MODULE_URL)};
import { createScenarioSandbox } from ${JSON.stringify(SANDBOX_MODULE_URL)};

const driver = await createProductDriver({
  endpoint: "legacy-node",
  sourceRoot: ${JSON.stringify(legacyDir)},
  launch: "node",
  nodeRuntime: ${JSON.stringify(runtime)},
  script: { path: ${JSON.stringify(join(legacyDir, "packages", "coding-agent", "dist", "bundle", "cli.js"))}, root: ${JSON.stringify(legacyDir)} },
  publicArgvPrefix: ["<node>", "packages/coding-agent/dist/bundle/cli.js"],
});
const sandbox = await createScenarioSandbox({ root: ${JSON.stringify(join(root, "runtime-sandbox"))}, cellKey: "runtime" });
const registry = new ProcessRegistry();
try {
  await runProductScenario(driver, {
    cell: ${JSON.stringify(dualCell("legacy-node"))}, mode: "json", arguments: [], environment: {}, timeoutMs: 1_000, maxOutputBytes: 8_192,
  }, sandbox, registry);
  process.stdout.write("UNEXPECTED_SUCCESS\\n");
} catch (error) {
  process.stdout.write(JSON.stringify({ name: error?.name, code: error?.code, message: error?.message }) + "\\n");
} finally {
  await registry.closeAll("runtime identity probe complete").catch(() => {});
  await sandbox.dispose();
}
`;
      const { child, markerPath } = await runIdentityReplacementProbe({
        root,
        target: runtimePath,
        replacement,
        caseName: "node-runtime",
        childSource,
      });
      assert.equal(child.code ?? 0, 0, `${child.stderr ?? ""}${child.stdout ?? ""}`);
      assert.equal(await pathExists(markerPath), true);
      assert.doesNotMatch(child.stdout, /UNEXPECTED_SUCCESS/u);
      assert.match(child.stdout, /ERR_PRODUCT_(?:INTEGRITY|PATH)/u);
    });
  });
});

test("launch identity rejects byte-identical pathname replacement after driver construction", async (t) => {
  await withTemporaryProducts(async ({
    root,
    repositoryRoot,
    legacyDir,
    rustCliPath,
    nodeCliPath,
    nativeBindingPath,
    legacyCliPath,
    artifacts,
  }) => {
    const cases = [
      {
        name: "standalone executable",
        target: rustCliPath,
        endpoint: "rust-standalone",
        createDriver: () => createRustStandaloneDriver({
          repositoryRoot,
          rustCli: artifacts.rustCli,
        }),
      },
      {
        name: "Node product script",
        target: nodeCliPath,
        endpoint: "rust-node",
        createDriver: () => createRustNodeDriver({
          repositoryRoot,
          nodeCli: artifacts.nodeCli,
          nativeBinding: artifacts.nativeBinding,
        }),
      },
      {
        name: "native binding",
        target: nativeBindingPath,
        endpoint: "rust-node",
        createDriver: () => createRustNodeDriver({
          repositoryRoot,
          nodeCli: artifacts.nodeCli,
          nativeBinding: artifacts.nativeBinding,
        }),
      },
    ];

    for (const entry of cases) {
      await t.test(entry.name, async () => {
        const driver = await entry.createDriver();
        const replacement = join(root, `${entry.name.replaceAll(" ", "-")}.replacement`);
        const backup = join(root, `${entry.name.replaceAll(" ", "-")}.construction-inode`);
        const sentinel = join(root, `${entry.name.replaceAll(" ", "-")}.must-not-run`);
        const restore = await replaceWithSameBytes(entry.target, replacement, backup);
        try {
          await assert.rejects(
            verifyProductDriverIdentity(driver),
            (error) => error instanceof ProductDriverError && error.code === "ERR_PRODUCT_INTEGRITY",
          );
          const sandbox = await createScenarioSandbox({
            root: join(root, `${entry.name.replaceAll(" ", "-")}-same-byte-sandbox`),
            cellKey: "same-byte-identity",
          });
          const registry = new ProcessRegistry();
          try {
            await assert.rejects(
              runProductScenario(driver, {
                cell: dualCell(entry.endpoint),
                mode: "json",
                arguments: [],
                environment: { SPAWN_SENTINEL: sentinel },
                timeoutMs: 1_000,
                maxOutputBytes: 8_192,
              }, sandbox, registry),
              (error) => error instanceof ProductDriverError && error.code === "ERR_PRODUCT_INTEGRITY",
            );
          } finally {
            await registry.closeAll("same-byte launch identity probe complete").catch(() => {});
            await sandbox.dispose();
          }
          assert.equal(await pathExists(sentinel), false);
        } finally {
          await restore();
        }
      });
    }

    await t.test("explicit Node runtime", async () => {
      const runtimePath = join(repositoryRoot, "tools", "node-runtime-same-byte");
      await mkdir(dirname(runtimePath), { recursive: true });
      await writeExecutable(runtimePath, await readFile(process.execPath));
      const driver = await createProductDriver({
        endpoint: "legacy-node",
        sourceRoot: legacyDir,
        launch: "node",
        nodeRuntime: { path: runtimePath, sha256: await sha256File(runtimePath) },
        script: { path: legacyCliPath, root: legacyDir },
        publicArgvPrefix: ["<node>", "packages/coding-agent/dist/bundle/cli.js"],
      });
      const replacement = join(root, "node-runtime-same-byte.replacement");
      const backup = join(root, "node-runtime-same-byte.construction-inode");
      const sentinel = join(root, "node-runtime-same-byte.must-not-run");
      const restore = await replaceWithSameBytes(runtimePath, replacement, backup);
      try {
        await assert.rejects(
          verifyProductDriverIdentity(driver),
          (error) => error instanceof ProductDriverError && error.code === "ERR_PRODUCT_INTEGRITY",
        );
        const sandbox = await createScenarioSandbox({
          root: join(root, "node-runtime-same-byte-sandbox"),
          cellKey: "same-byte-runtime",
        });
        const registry = new ProcessRegistry();
        try {
          await assert.rejects(
            runProductScenario(driver, {
              cell: dualCell("legacy-node"),
              mode: "json",
              arguments: [],
              environment: { SPAWN_SENTINEL: sentinel },
              timeoutMs: 1_000,
              maxOutputBytes: 8_192,
            }, sandbox, registry),
            (error) => error instanceof ProductDriverError && error.code === "ERR_PRODUCT_INTEGRITY",
          );
        } finally {
          await registry.closeAll("same-byte runtime identity probe complete").catch(() => {});
          await sandbox.dispose();
        }
        assert.equal(await pathExists(sentinel), false);
      } finally {
        await restore();
      }
    });
  });
});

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

test("RPC step sequences wait for declared product records before sending the next command", async () => {
  await withTemporaryProducts(async ({ root, drivers }) => {
    const sandbox = await createScenarioSandbox({
      root: join(root, "rpc-sequence-sandbox"),
      cellKey: "rpc-sequence",
    });
    const registry = new ProcessRegistry();
    try {
      const scenario = scenarioFor(dualCell("rust-standalone"), {
        mode: "rpc",
        environment: { FIXTURE_BEHAVIOR: "rpc-sequence" },
        stdin: undefined,
        rpcSteps: [
          {
            send: { type: "first", id: "first" },
            waitFor: { type: "barrier", state: "first-blocked" },
          },
          {
            send: { type: "release", id: "release-first" },
            waitFor: { type: "response", id: "first", success: true },
          },
          {
            send: { type: "second", id: "second" },
            waitFor: { type: "response", id: "second", success: true },
          },
        ],
      });
      const result = await runProductScenario(
        drivers["rust-standalone"],
        scenario,
        sandbox,
        registry,
      );
      assert.deepEqual(
        result.stdout.trim().split("\n").map((line) => JSON.parse(line).type),
        ["barrier", "response", "response"],
      );
    } finally {
      await registry.closeAll("RPC sequence test complete");
      await sandbox.dispose();
    }
  });
});

test("batched RPC stdin crosses the declared causal barrier", async () => {
  await withTemporaryProducts(async ({ root, drivers }) => {
    const sandbox = await createScenarioSandbox({
      root: join(root, "rpc-batch-sandbox"),
      cellKey: "rpc-batch",
    });
    const registry = new ProcessRegistry();
    try {
      const result = await runProductScenario(
        drivers["rust-standalone"],
        scenarioFor(dualCell("rust-standalone"), {
          mode: "rpc",
          environment: { FIXTURE_BEHAVIOR: "rpc-sequence" },
          stdin: [
            JSON.stringify({ type: "first", id: "first" }),
            JSON.stringify({ type: "second", id: "second" }),
            "",
          ].join("\n"),
        }),
        sandbox,
        registry,
      );
      const responses = result.stdout.trim().split("\n").map((line) => JSON.parse(line));
      assert.equal(responses.find(({ id }) => id === "second").success, false);
    } finally {
      await registry.closeAll("RPC batch test complete");
      await sandbox.dispose();
    }
  });
});

test("RPC step sequences consume matched records before repeated selectors", async () => {
  await withTemporaryProducts(async ({ root, drivers }) => {
    const sandbox = await createScenarioSandbox({
      root: join(root, "rpc-repeated-selector-sandbox"),
      cellKey: "rpc-repeated-selector",
    });
    const registry = new ProcessRegistry();
    try {
      const result = await runProductScenario(
          drivers["rust-standalone"],
          scenarioFor(dualCell("rust-standalone"), {
            mode: "rpc",
            environment: { FIXTURE_BEHAVIOR: "rpc-single-tick" },
            stdin: undefined,
            timeoutMs: 250,
            rpcSteps: [
              {
                send: { type: "first", id: "first" },
                waitFor: { type: "response", id: "first", success: true },
              },
              { waitFor: { type: "tick" } },
              { waitFor: { type: "tick" } },
            ],
          }),
          sandbox,
          registry,
        );
      assert.equal(result.outcome.status, "timeout");
    } finally {
      await registry.closeAll("RPC repeated selector test complete").catch(() => {});
      await sandbox.dispose();
    }
  });
});

test("RPC step sequences bound unmatched records and partial buffered text", async () => {
  await withTemporaryProducts(async ({ root, drivers }) => {
    for (const behavior of ["rpc-flood", "rpc-trailing-partial"]) {
      const sandbox = await createScenarioSandbox({
        root: join(root, `rpc-bound-${behavior}`),
        cellKey: behavior,
      });
      const registry = new ProcessRegistry();
      try {
        await assert.rejects(
          runProductScenario(
            drivers["rust-standalone"],
            scenarioFor(dualCell("rust-standalone"), {
              mode: "rpc",
              environment: { FIXTURE_BEHAVIOR: behavior },
              stdin: undefined,
              maxOutputBytes: 512,
              rpcSteps: [{
                send: { type: "first", id: "first" },
                waitFor: { type: "response", id: "first", success: true },
              }],
            }),
            sandbox,
            registry,
          ),
          (error) => /RPC sequence/u.test(error?.cause?.message ?? error?.message ?? ""),
        );
      } finally {
        await registry.closeAll("RPC bound test complete").catch(() => {});
        await sandbox.dispose();
      }
    }
  });
});

test("RPC step sequences fail on invalid or flooding output after the final match", async () => {
  await withTemporaryProducts(async ({ root, drivers }) => {
    for (const behavior of ["rpc-trailing-invalid", "rpc-trailing-flood"]) {
      const sandbox = await createScenarioSandbox({
        root: join(root, `rpc-trailing-${behavior}`),
        cellKey: behavior,
      });
      const registry = new ProcessRegistry();
      try {
        await assert.rejects(
          runProductScenario(
            drivers["rust-standalone"],
            scenarioFor(dualCell("rust-standalone"), {
              mode: "rpc",
              environment: { FIXTURE_BEHAVIOR: behavior },
              stdin: undefined,
              maxOutputBytes: 512,
              rpcSteps: [{
                send: { type: "first", id: "first" },
                waitFor: { type: "response", id: "first", success: true },
              }],
            }),
            sandbox,
            registry,
          ),
          (error) => /RPC sequence|JSON/u.test(error?.cause?.message ?? error?.message ?? ""),
        );
      } finally {
        await registry.closeAll("RPC trailing output test complete").catch(() => {});
        await sandbox.dispose();
      }
    }
  });
});

test("prepared RPC step sequences can release a deterministic fixture barrier", async () => {
  await withTemporaryProducts(async ({ root, drivers }) => {
    const sandbox = await createScenarioSandbox({
      root: join(root, "rpc-control-sandbox"),
      cellKey: "rpc-control",
    });
    const registry = new ProcessRegistry();
    let released = false;
    try {
      const scenario = scenarioFor(dualCell("rust-standalone"), {
        mode: "rpc",
        environment: { FIXTURE_BEHAVIOR: "rpc-echo" },
        stdin: undefined,
        prepare: async () => ({
          rpcSteps: [
            {
              send: { type: "first", id: "first" },
              waitFor: { type: "response", id: "first", success: true },
            },
            { control: async () => { released = true; } },
            {
              send: { type: "second", id: "second" },
              waitFor: { type: "response", id: "second", success: true },
            },
          ],
        }),
      });
      const result = await runProductScenario(
        drivers["rust-standalone"],
        scenario,
        sandbox,
        registry,
      );
      assert.equal(result.outcome.status, "exited");
      assert.equal(released, true);
    } finally {
      await registry.closeAll("RPC control test complete");
      await sandbox.dispose();
    }
  });
});

test("prepared product executions spawn the verified product for every segment", async () => {
  await withTemporaryProducts(async ({ root, drivers }) => {
    const sandbox = await createScenarioSandbox({
      root: join(root, "product-executions-sandbox"),
      cellKey: "product-executions",
    });
    const registry = new ProcessRegistry();
    try {
      const scenario = scenarioFor(dualCell("rust-standalone"), {
        prepare: async () => ({
          productExecutions: [
            { environment: { TEST_MARKER: "first-execution" } },
            { environment: { TEST_MARKER: "second-execution" } },
          ],
        }),
      });
      const result = await runProductScenario(
        drivers["rust-standalone"],
        scenario,
        sandbox,
        registry,
      );
      assert.equal(result.kind, "product-sequence-result");
      assert.equal(result.executionCount, 2);
      assert.equal(result.executions.length, 2);
      const reports = result.executions.map((execution) => JSON.parse(execution.stdout));
      assert.deepEqual(reports.map(({ env }) => env.marker), [
        "first-execution",
        "second-execution",
      ]);
      assert.equal(result.stdout, result.executions.map(({ stdout }) => stdout).join(""));
      assert.deepEqual(result.outcome, { status: "exited", exitCode: 0, signal: null });
      const evidence = getProductResultEvidence(result);
      assert.equal(evidence.executions.length, 2);
      assert.deepEqual(
        evidence.executions.map(({ stdout }) => JSON.parse(stdout).env.marker),
        ["first-execution", "second-execution"],
      );
      assert.equal(registry.snapshot().children, 0);
      assertDeepFrozen(result);
    } finally {
      await registry.closeAll("product executions test complete");
      await sandbox.dispose();
    }
  });
});

test("prepared product executions stop after the first failed segment", async () => {
  await withTemporaryProducts(async ({ root, drivers }) => {
    const sandbox = await createScenarioSandbox({
      root: join(root, "product-executions-failure-sandbox"),
      cellKey: "product-executions-failure",
    });
    const registry = new ProcessRegistry();
    const secondSpawned = join(root, "second-execution-spawned");
    try {
      const scenario = scenarioFor(dualCell("rust-standalone"), {
        prepare: async () => ({
          productExecutions: [
            { environment: { FIXTURE_BEHAVIOR: "nonzero" } },
            { environment: { SPAWN_SENTINEL: secondSpawned } },
          ],
        }),
      });
      const result = await runProductScenario(
        drivers["rust-standalone"],
        scenario,
        sandbox,
        registry,
      );
      assert.equal(result.kind, "product-sequence-result");
      assert.equal(result.executionCount, 1);
      assert.equal(result.executions.length, 1);
      assert.deepEqual(result.outcome, { status: "exited", exitCode: 7, signal: null });
      assert.equal(await pathExists(secondSpawned), false);
      assert.equal(registry.snapshot().children, 0);
    } finally {
      await registry.closeAll("failed product executions test complete");
      await sandbox.dispose();
    }
  });
});

test("prepared product executions retain a failed final segment at top level", async () => {
  await withTemporaryProducts(async ({ root, drivers }) => {
    const sandbox = await createScenarioSandbox({
      root: join(root, "product-executions-final-failure-sandbox"),
      cellKey: "product-executions-final-failure",
    });
    const registry = new ProcessRegistry();
    try {
      const result = await runProductScenario(
        drivers["rust-standalone"],
        scenarioFor(dualCell("rust-standalone"), {
          prepare: async () => ({
            productExecutions: [
              { environment: { TEST_MARKER: "first-success" } },
              { environment: { FIXTURE_BEHAVIOR: "nonzero" } },
            ],
          }),
        }),
        sandbox,
        registry,
      );
      assert.equal(result.executionCount, 2);
      assert.equal(result.plannedExecutionCount, 2);
      assert.deepEqual(result.executions.map(({ outcome }) => outcome.exitCode), [0, 7]);
      assert.deepEqual(result.outcome, { status: "exited", exitCode: 7, signal: null });
    } finally {
      await registry.closeAll("final failed product execution test complete");
      await sandbox.dispose();
    }
  });
});

test("prepared product executions preserve unframed output per segment", async () => {
  await withTemporaryProducts(async ({ root, drivers }) => {
    const sandbox = await createScenarioSandbox({
      root: join(root, "product-executions-unframed-sandbox"),
      cellKey: "product-executions-unframed",
    });
    const registry = new ProcessRegistry();
    try {
      const result = await runProductScenario(
        drivers["rust-standalone"],
        scenarioFor(dualCell("rust-standalone"), {
          prepare: async () => ({
            productExecutions: [
              { environment: { FIXTURE_BEHAVIOR: "no-newline", TEST_MARKER: "first" } },
              { environment: { FIXTURE_BEHAVIOR: "no-newline", TEST_MARKER: "second" } },
            ],
          }),
        }),
        sandbox,
        registry,
      );
      assert.throws(() => JSON.parse(result.stdout));
      assert.deepEqual(
        result.executions.map(({ stdout }) => JSON.parse(stdout).env.marker),
        ["first", "second"],
      );
      const evidence = getProductResultEvidence(result);
      assert.deepEqual(
        evidence.executions.map(({ stdout }) => JSON.parse(stdout).env.marker),
        ["first", "second"],
      );
    } finally {
      await registry.closeAll("unframed product executions test complete");
      await sandbox.dispose();
    }
  });
});

test("prepared product executions bound aggregate output to the scenario limit", async () => {
  await withTemporaryProducts(async ({ root, drivers }) => {
    const sandbox = await createScenarioSandbox({
      root: join(root, "product-executions-aggregate-bound-sandbox"),
      cellKey: "product-executions-aggregate-bound",
    });
    const registry = new ProcessRegistry();
    try {
      const result = await runProductScenario(
        drivers["rust-standalone"],
        scenarioFor(dualCell("rust-standalone"), {
          maxOutputBytes: 8,
          prepare: async () => ({
            productExecutions: [
              { environment: { FIXTURE_BEHAVIOR: "short-output" } },
              { environment: { FIXTURE_BEHAVIOR: "short-output" } },
            ],
          }),
        }),
        sandbox,
        registry,
      );
      assert.equal(result.executionCount, 2);
      assert.equal(result.stdout, "abcdeabc");
      assert.equal(result.stdoutBytes, 10);
      assert.equal(result.stdoutTruncated, true);
    } finally {
      await registry.closeAll("aggregate output bound test complete");
      await sandbox.dispose();
    }
  });
});

test("prepared product executions preserve invalid UTF-8 bytes across aggregate bounds", async () => {
  await withTemporaryProducts(async ({ root, drivers }) => {
    const sandbox = await createScenarioSandbox({
      root: join(root, "product-executions-invalid-utf8-sandbox"),
      cellKey: "product-executions-invalid-utf8",
    });
    const registry = new ProcessRegistry();
    try {
      const result = await runProductScenario(
        drivers["rust-standalone"],
        scenarioFor(dualCell("rust-standalone"), {
          maxOutputBytes: 6,
          prepare: async () => ({
            productExecutions: [
              { environment: { FIXTURE_BEHAVIOR: "invalid-utf8" } },
              { environment: { FIXTURE_BEHAVIOR: "invalid-utf8" } },
            ],
          }),
        }),
        sandbox,
        registry,
      );
      const evidence = getProductResultEvidence(result);
      assert.deepEqual(evidence.executions.map(({ stdout }) => [...stdout]), [
        [0xff, 0x00, 0x61],
        [0xff, 0x00, 0x61],
      ]);
      assert.deepEqual([...evidence.stdout], [0xff, 0x00, 0x61, 0xff, 0x00, 0x61]);
      assert.equal(result.stdout, evidence.stdout.toString("utf8"));
      assert.equal(result.stdoutBytes, 6);
      assert.equal(result.stdoutTruncated, false);
    } finally {
      await registry.closeAll("invalid UTF-8 product executions test complete");
      await sandbox.dispose();
    }
  });
});

test("prepared product executions require exactly two segments", async () => {
  await withTemporaryProducts(async ({ root, drivers }) => {
    const sandbox = await createScenarioSandbox({
      root: join(root, "product-executions-validation-sandbox"),
      cellKey: "product-executions-validation",
    });
    const registry = new ProcessRegistry();
    try {
      await assert.rejects(
        runProductScenario(
          drivers["rust-standalone"],
          scenarioFor(dualCell("rust-standalone"), {
            prepare: async () => ({ productExecutions: [{}] }),
          }),
          sandbox,
          registry,
        ),
        (error) => error instanceof ProductDriverError &&
          error.code === "ERR_PRODUCT_INPUT" &&
          /exactly two/u.test(error.message),
      );
      assert.deepEqual(registry.snapshot(), { children: 0, closeables: 0 });
    } finally {
      await registry.closeAll("product executions validation complete");
      await sandbox.dispose();
    }
  });
});

test("prepared product executions reject extra segments and RPC steps outside RPC mode", async (t) => {
  await withTemporaryProducts(async ({ root, drivers }) => {
    for (const entry of [
      {
        name: "three segments",
        productExecutions: [{}, {}, {}],
        message: /exactly two/u,
      },
      {
        name: "RPC steps in JSON mode",
        productExecutions: [
          {
            stdin: undefined,
            rpcSteps: [{
              send: { type: "probe", id: "probe" },
              waitFor: { type: "response", id: "probe", success: true },
            }],
          },
          {},
        ],
        message: /RPC mode/u,
      },
    ]) {
      await t.test(entry.name, async () => {
        const sandbox = await createScenarioSandbox({
          root: join(root, `product-executions-${entry.name.replaceAll(" ", "-")}`),
          cellKey: entry.name,
        });
        const registry = new ProcessRegistry();
        try {
          await assert.rejects(
            runProductScenario(
              drivers["rust-standalone"],
              scenarioFor(dualCell("rust-standalone"), {
                prepare: async () => ({ productExecutions: entry.productExecutions }),
              }),
              sandbox,
              registry,
            ),
            (error) => error instanceof ProductDriverError && entry.message.test(error.message),
          );
          assert.deepEqual(registry.snapshot(), { children: 0, closeables: 0 });
        } finally {
          await registry.closeAll("invalid product executions test complete");
          await sandbox.dispose();
        }
      });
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
    const scenarios = completeBaselineScenarios(candidate);
    const options = {
      ...runOptions({
        root,
        tree,
        runName: "baseline-mismatch",
        cases: [{ scenarios }],
        requiredCells: scenarios.map(({ cell }) => cell),
      }),
      oracle: reviewed.oracle,
    };

    const result = await runBaseline(options);
    assert.deepEqual(result.cells.map(({ state }) => state), ["Failed", "Failed"]);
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

test("baseline mismatch publishes machine-readable non-receipt evidence linkage", async () => {
  await withTemporaryProducts(async ({ root, ...tree }) => {
    const reviewed = await createReviewedOracle({ root, tree, value: "oracle-value" });
    const candidate = scenarioFor(dualCell("rust-standalone"), {
      environment: { SEMANTIC_VALUE: "candidate-value" },
    });
    const scenarios = completeBaselineScenarios(candidate);
    const options = {
      ...runOptions({
        root,
        tree,
        runName: "baseline-linked-failure",
        cases: [{ scenarios }],
        requiredCells: scenarios.map(({ cell }) => cell),
      }),
      oracle: reviewed.oracle,
    };
    const result = await runBaseline(options);
    const [cell] = result.cells;
    assert.equal(cell.state, "Failed");
    assert.deepEqual(
      cell.evidence.raw.map(({ kind }) => kind).sort(),
      ["driver-identity", "process-result", "stderr", "stdout"],
    );
    assert.deepEqual(
      cell.evidence.semantic.map(({ kind }) => kind).sort(),
      ["baseline-reference", "comparison", "normalized"],
    );
    assert.equal(typeof cell.failureManifest?.path, "string");
    const failure = JSON.parse(
      await readFile(join(options.runDirectory, cell.failureManifest.path), "utf8"),
    );
    assert.equal(failure.kind, "baseline-failure-manifest");
    assert.equal(failure.coverageKind, "non-receipt");
    assert.equal(failure.runId, options.runId);
    assert.deepEqual(failure.cell, candidate.cell);
    assert.equal(failure.state, "Failed");
    assert.equal(failure.oracle.sha256, reviewed.oracle.sha256);
    assert.deepEqual(failure.evidence, cell.evidence);
    assert.equal(await pathExists(join(options.runDirectory, "index.json")), false);
    assert.deepEqual((await listFiles(options.runDirectory)).filter((path) => path.startsWith("receipts/")), []);
    assertDeepFrozen(cell.evidence);
  });
});

test("raw publication preserves bytes and survives projector, normalizer, and spawn failures", async (t) => {
  await withTemporaryProducts(async ({ root, ...tree }) => {
    await t.test("invalid UTF-8 bytes", async () => {
      const reviewed = await createReviewedOracle({
        root,
        tree,
        semantic: { value: "constant" },
      });
      const candidate = scenarioFor(dualCell("rust-standalone"), {
        environment: { FIXTURE_BEHAVIOR: "invalid-utf8" },
        projectorExport: "constantProjector",
      });
      const scenarios = completeBaselineScenarios(candidate, {
        projectorExport: "constantProjector",
      });
      const options = {
        ...runOptions({
          root,
          tree,
          runName: "raw-invalid-utf8",
          cases: [{ scenarios }],
          requiredCells: scenarios.map(({ cell }) => cell),
        }),
        oracle: reviewed.oracle,
      };
      const result = await runBaseline(options);
      const stdout = result.cells[0].evidence.raw.find(({ kind }) => kind === "stdout");
      assert.deepEqual(await readFile(join(options.runDirectory, stdout.path)), Buffer.from([0xff, 0x00, 0x61]));
    });

    const observationFailures = [
      {
        name: "projector failure",
        code: "projector-failed",
        configure(scenario) {
          scenario.projectorExport = "throwingProjector";
        },
      },
      {
        name: "normalizer failure",
        code: "normalizer-failed",
        configure(scenario) {
          scenario.projectorExport = "invalidValueProjector";
        },
      },
    ];
    for (const entry of observationFailures) {
      await t.test(entry.name, async () => {
        const reviewed = await createReviewedOracle({ root, tree });
        const candidate = scenarioFor(dualCell("rust-standalone"));
        entry.configure(candidate);
        const scenarios = completeBaselineScenarios(candidate);
        const options = {
          ...runOptions({
            root,
            tree,
            runName: `raw-${entry.name.replaceAll(" ", "-")}`,
            cases: [{ scenarios }],
            requiredCells: scenarios.map(({ cell }) => cell),
          }),
          oracle: reviewed.oracle,
        };
        const result = await runBaseline(options);
        assert.equal(result.cells[0].state, "Blocked");
        assert.equal(result.cells[0].evidence.raw.length >= 4, true);
        const failureRef = result.cells[0].evidence.semantic.find(({ kind }) => kind === "observation-failure");
        const failure = JSON.parse(await readFile(join(options.runDirectory, failureRef.path), "utf8"));
        assert.deepEqual(failure, { kind: "observation-failure", code: entry.code });
        assert.equal(JSON.stringify(result).includes("secret-marker"), false);
        assert.equal((await readFile(join(options.runDirectory, failureRef.path), "utf8")).includes("secret-marker"), false);
      });
    }

    await t.test("spawn failure", async (t_) => {
      if (process.platform === "win32") {
        t_.skip("deterministic missing-interpreter spawn failure is Unix-specific");
        return;
      }
      const invalidPath = join(tree.repositoryRoot, "target", "debug", "pi-missing-interpreter");
      await writeExecutable(invalidPath, "#!/definitely/missing/pi-core-interpreter\n");
      const artifact = { path: invalidPath, sha256: await sha256File(invalidPath) };
      const driver = await createRustStandaloneDriver({ repositoryRoot: tree.repositoryRoot, rustCli: artifact });
      const reviewed = await createReviewedOracle({ root, tree });
      const scenario = scenarioFor(dualCell("rust-standalone"));
      const scenarios = completeBaselineScenarios(scenario);
      const options = {
        ...runOptions({
          root,
          tree,
          runName: "raw-spawn-failure",
          cases: [{ scenarios }],
          requiredCells: scenarios.map(({ cell }) => cell),
        }),
        drivers: {
          "rust-standalone": driver,
          "rust-node": tree.drivers["rust-node"],
        },
        artifacts: { ...tree.artifacts, rustCli: artifact },
        oracle: reviewed.oracle,
      };
      const result = await runBaseline(options);
      assert.equal(result.cells[0].state, "Blocked");
      const processRef = result.cells[0].evidence.raw.find(({ kind }) => kind === "process-result");
      const processEvidence = JSON.parse(await readFile(join(options.runDirectory, processRef.path), "utf8"));
      assert.equal(processEvidence.outcome.status, "spawn-error");
      assert.equal(typeof processEvidence.spawn.cleanupErrorCount, "number");
      assert.equal(JSON.stringify(processEvidence).includes(root), false);
    });
  });
});

test("baseline applies only declared normalizers before semantic comparison", async () => {
  await withTemporaryProducts(async ({ root, ...tree }) => {
    const oracleTimestamp = "2026-11-28T10:00:00Z";
    const normalizationContext = {
      replacements: {
        timestamps: [{ source: oracleTimestamp, placeholder: "<timestamp:1>" }],
      },
    };
    const reviewed = await createReviewedOracle({
      root,
      tree,
      semantic: { value: "shared-value", volatile: "<timestamp:1>" },
      normalizers: [...TEST_NORMALIZERS],
      normalizerContext: normalizationContext,
    });
    const candidate = scenarioFor(dualCell("rust-standalone"), {
      environment: { VOLATILE_VALUE: oracleTimestamp },
      normalizers: [...TEST_NORMALIZERS],
      normalizerContext: normalizationContext,
    });
    const scenarios = completeBaselineScenarios(candidate, {
      environment: { VOLATILE_VALUE: oracleTimestamp },
    });
    const options = {
      ...runOptions({
        root,
        tree,
        runName: "baseline-normalized",
        cases: [{ scenarios }],
        requiredCells: scenarios.map(({ cell }) => cell),
      }),
      oracle: reviewed.oracle,
    };
    const result = await runBaseline(options);
    assert.deepEqual(result.cells.map(({ state }) => state), ["R", "R"]);

    const undeclared = {
      ...candidate,
      normalizers: ["unreviewed-normalizer"],
      environment: { ...candidate.environment, SPAWN_SENTINEL: join(root, "must-not-spawn") },
    };
    const undeclaredScenarios = completeBaselineScenarios(undeclared);
    await assert.rejects(
      runBaseline({
        ...runOptions({
          root,
          tree,
          runName: "baseline-unknown-normalizer",
          cases: [{ scenarios: undeclaredScenarios }],
          requiredCells: undeclaredScenarios.map(({ cell }) => cell),
        }),
        oracle: reviewed.oracle,
      }),
      /unknown normalizer/i,
    );
    assert.equal(await pathExists(join(root, "must-not-spawn")), false);

    const regressionSentinel = join(root, "invalid-regression-must-not-spawn");
    const invalidRegressionScenarios = completeBaselineScenarios(
      scenarioFor(dualCell("rust-standalone"), {
        environment: { SPAWN_SENTINEL: regressionSentinel },
      }),
      { environment: { SPAWN_SENTINEL: regressionSentinel } },
    );
    invalidRegressionScenarios.at(-1).regressionReference = 42;
    await assert.rejects(
      runBaseline({
        ...runOptions({
          root,
          tree,
          runName: "baseline-invalid-regression-reference",
          cases: [{ scenarios: invalidRegressionScenarios }],
          requiredCells: invalidRegressionScenarios.map(({ cell }) => cell),
        }),
        oracle: reviewed.oracle,
      }),
      (error) => error instanceof RunModeError,
    );
    assert.equal(await pathExists(regressionSentinel), false);
  });
});

test("scenario normalizer lists exactly match the manifest declaration", async (t) => {
  await withTemporaryProducts(async ({ root, ...tree }) => {
    const exactScenarios = ["legacy-node", "rust-standalone", "rust-node"].map((endpoint) =>
      scenarioFor(dualCell(endpoint), { normalizers: [...TEST_NORMALIZERS] }));
    const exactResult = await runFormal(runOptions({
      root,
      tree,
      runName: "normalizers-exact-order",
      cases: [{ scenarios: exactScenarios }],
      requiredCells: exactScenarios.map(({ cell }) => cell),
    }));
    assert.deepEqual(exactResult.cells.map(({ state }) => state), ["D", "D", "D"]);

    const invalidLists = [
      ["missing", TEST_NORMALIZERS.slice(0, -1)],
      ["extra known", [...TEST_NORMALIZERS, "temp-paths"]],
      ["reordered", [...TEST_NORMALIZERS].reverse()],
      ["duplicate", [...TEST_NORMALIZERS, TEST_NORMALIZERS[0]]],
    ];
    for (const [name, normalizers] of invalidLists) {
      await t.test(name, async () => {
        const sentinel = join(root, `normalizers-${name.replaceAll(" ", "-")}.must-not-run`);
        const scenarios = ["legacy-node", "rust-standalone", "rust-node"].map((endpoint) =>
          scenarioFor(dualCell(endpoint), {
            normalizers: [...normalizers],
            environment: { SPAWN_SENTINEL: sentinel },
          }));
        const options = runOptions({
          root,
          tree,
          runName: `normalizers-${name.replaceAll(" ", "-")}`,
          cases: [{ scenarios }],
          requiredCells: scenarios.map(({ cell }) => cell),
        });
        await assert.rejects(
          runFormal(options),
          (error) => error instanceof RunModeError && error.code === "ERR_RUN_NORMALIZER",
        );
        assert.equal(await pathExists(sentinel), false);
      });
    }

    await t.test("endpoint inconsistent", async () => {
      const sentinel = join(root, "normalizers-endpoint-inconsistent.must-not-run");
      const scenarios = ["legacy-node", "rust-standalone", "rust-node"].map((endpoint) =>
        scenarioFor(dualCell(endpoint), {
          normalizers: [...TEST_NORMALIZERS],
          environment: { SPAWN_SENTINEL: sentinel },
        }));
      scenarios.at(-1).normalizers = TEST_NORMALIZERS.slice(0, -1);
      const options = runOptions({
        root,
        tree,
        runName: "normalizers-endpoint-inconsistent",
        cases: [{ scenarios }],
        requiredCells: scenarios.map(({ cell }) => cell),
      });
      await assert.rejects(runFormal(options), (error) => error instanceof RunModeError);
      assert.equal(await pathExists(sentinel), false);
    });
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
    assert.equal(capture.manifestSha256, tree.manifestSha256);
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

test("formal execution never trusts a caller projector paired with another module hash", async () => {
  await withTemporaryProducts(async ({ root, ...tree }) => {
    const sentinel = join(root, "unbound-projector-must-not-run");
    const values = {
      "legacy-node": "legacy-value",
      "rust-standalone": "standalone-value",
      "rust-node": "node-value",
    };
    const scenarios = Object.entries(values).map(([endpoint, value]) =>
      scenarioFor(dualCell(endpoint), {
        environment: {
          SEMANTIC_VALUE: value,
          SPAWN_SENTINEL: sentinel,
        },
        project: () => ({ value: "caller-constant" }),
      }));
    const options = runOptions({
      root,
      tree,
      runName: "unbound-caller-projector",
      cases: [{ scenarios }],
      requiredCells: scenarios.map(({ cell }) => cell),
    });
    await assert.rejects(runFormal(options), (error) => error instanceof RunModeError);
    assert.equal(await pathExists(sentinel), false);
    assert.equal(await pathExists(options.runDirectory), false);
  });
});

test("formal execution resolves callbacks only from the verified scenario module", async (t) => {
  await t.test("verified throwing projector controls the outcome", async () => {
    await withTemporaryProducts(async ({ root, ...tree }) => {
      const sentinels = Object.fromEntries(
        ["legacy-node", "rust-standalone", "rust-node"].map((endpoint) => [
          endpoint,
          join(root, `verified-projector-${endpoint}`),
        ]),
      );
      const scenarios = ["legacy-node", "rust-standalone", "rust-node"].map((endpoint) =>
        declarativeScenarioFor(dualCell(endpoint), {
          projectorExport: "throwingProjector",
          environment: {
            SEMANTIC_VALUE: `${endpoint}-value`,
            SPAWN_SENTINEL: sentinels[endpoint],
          },
        }));
      const options = runOptions({
        root,
        tree,
        runName: "verified-throwing-projector",
        cases: [{ scenarios }],
        requiredCells: scenarios.map(({ cell }) => cell),
      });
      const result = await runFormal(options);
      assert.deepEqual(result.cells.map(({ state }) => state), ["Blocked", "Blocked", "Blocked"]);
      for (const sentinel of Object.values(sentinels)) assert.equal(await pathExists(sentinel), true);
      assert.equal(result.cells.some(({ state }) => state === "D"), false);
    });
  });

  for (const entry of [
    { name: "missing projector export", projectorExport: "missingProjector" },
    { name: "non-function projector export", projectorExport: "nonFunctionProjector" },
  ]) {
    await t.test(entry.name, async () => {
      await withTemporaryProducts(async ({ root, ...tree }) => {
        const sentinel = join(root, `${entry.name.replaceAll(" ", "-")}.must-not-run`);
        const scenarios = ["legacy-node", "rust-standalone", "rust-node"].map((endpoint) =>
          declarativeScenarioFor(dualCell(endpoint), {
            projectorExport: entry.projectorExport,
            environment: { SPAWN_SENTINEL: sentinel },
          }));
        const options = runOptions({
          root,
          tree,
          runName: entry.name.replaceAll(" ", "-"),
          cases: [{ scenarios }],
          requiredCells: scenarios.map(({ cell }) => cell),
        });
        await assert.rejects(
          runFormal(options),
          (error) => error instanceof RunModeError && error.code === "ERR_RUN_PROVENANCE",
        );
        assert.equal(await pathExists(sentinel), false);
        assert.equal(await pathExists(options.runDirectory), false);
      });
    });
  }

  await t.test("raw prepare callback is rejected before sandbox creation", async () => {
    await withTemporaryProducts(async ({ root, ...tree }) => {
      const sentinel = join(root, "raw-prepare.must-not-run");
      const scenarios = ["legacy-node", "rust-standalone", "rust-node"].map((endpoint) =>
        declarativeScenarioFor(dualCell(endpoint), { environment: { SPAWN_SENTINEL: sentinel } }));
      scenarios.at(-1).prepare = async () => ({ arguments: [] });
      const options = runOptions({
        root,
        tree,
        runName: "raw-prepare-callback",
        cases: [{ scenarios }],
        requiredCells: scenarios.map(({ cell }) => cell),
      });
      await assert.rejects(
        runFormal(options),
        (error) => error instanceof RunModeError && error.code === "ERR_RUN_INPUT",
      );
      assert.equal(await pathExists(sentinel), false);
      assert.equal(await pathExists(options.sandboxRoot), false);
    });
  });

  await t.test("projector export cannot be borrowed from another module", async () => {
    await withTemporaryProducts(async ({ root, ...tree }) => {
      const sentinel = join(root, "foreign-projector.must-not-run");
      const scenarios = ["legacy-node", "rust-standalone", "rust-node"].map((endpoint) =>
        declarativeScenarioFor(dualCell(endpoint), { environment: { SPAWN_SENTINEL: sentinel } }));
      for (const scenario of scenarios) {
        scenario.projectorReference = "conformance/legacy-pi-core/drivers/run.mjs";
      }
      const options = runOptions({
        root,
        tree,
        runName: "foreign-projector-module",
        cases: [{ scenarios }],
        requiredCells: scenarios.map(({ cell }) => cell),
      });
      await assert.rejects(
        runFormal(options),
        (error) => error instanceof RunModeError && error.code === "ERR_RUN_PROVENANCE",
      );
      assert.equal(await pathExists(sentinel), false);
    });
  });
});

test("scenario module identity is stable across import, execution, and publication", async (t) => {
  await t.test("same-byte replacement during import fails before products", async () => {
    await withTemporaryProducts(async ({ root, ...tree }) => {
      const modulePath = join(tree.repositoryRoot, ...TEST_PROJECTOR_PATH.split("/"));
      const replacement = join(root, "scenario-import.replacement.mjs");
      const backup = join(root, "scenario-import.original.mjs");
      const sentinel = join(root, "scenario-import.must-not-run");
      await writeSameByteReplacement(modulePath, replacement);
      const scenarios = ["legacy-node", "rust-standalone", "rust-node"].map((endpoint) =>
        declarativeScenarioFor(dualCell(endpoint), { environment: { SPAWN_SENTINEL: sentinel } }));
      const options = runOptions({
        root,
        tree,
        runName: "scenario-replaced-during-import",
        cases: [{ scenarios }],
        requiredCells: scenarios.map(({ cell }) => cell),
      });
      try {
        await withEnvironment({
          TEST_SCENARIO_REPLACE_DURING_IMPORT: "1",
          TEST_SCENARIO_REPLACE_TARGET: modulePath,
          TEST_SCENARIO_REPLACEMENT: replacement,
          TEST_SCENARIO_REPLACE_BACKUP: backup,
        }, () => assert.rejects(
          runFormal(options),
          (error) => error instanceof RunModeError && error.code === "ERR_RUN_PROVENANCE",
        ));
        assert.equal(await pathExists(sentinel), false);
        assert.equal(await pathExists(options.runDirectory), false);
      } finally {
        if (await pathExists(backup)) {
          await rm(modulePath, { force: true });
          await rename(backup, modulePath);
        }
      }
    });
  });

  await t.test("same-byte replacement after execution prevents final publication", async () => {
    await withTemporaryProducts(async ({ root, ...tree }) => {
      const modulePath = join(tree.repositoryRoot, ...TEST_PROJECTOR_PATH.split("/"));
      const replacement = join(root, "scenario-final.replacement.mjs");
      const backup = join(root, "scenario-final.original.mjs");
      const sentinel = join(root, "scenario-final.did-run");
      await writeSameByteReplacement(modulePath, replacement);
      const scenarios = ["legacy-node", "rust-standalone", "rust-node"].map((endpoint) =>
        declarativeScenarioFor(dualCell(endpoint), {
          projectorExport: "replacingProjector",
          environment: { SPAWN_SENTINEL: sentinel },
        }));
      const options = runOptions({
        root,
        tree,
        runName: "scenario-replaced-before-publication",
        cases: [{ scenarios }],
        requiredCells: scenarios.map(({ cell }) => cell),
      });
      try {
        await withEnvironment({
          TEST_SCENARIO_REPLACE_DURING_IMPORT: undefined,
          TEST_SCENARIO_REPLACE_TARGET: modulePath,
          TEST_SCENARIO_REPLACEMENT: replacement,
          TEST_SCENARIO_REPLACE_BACKUP: backup,
          TEST_SCENARIO_REPLACE_ENDPOINT: "rust-node",
        }, () => assert.rejects(
          runFormal(options),
          (error) => error instanceof RunModeError && error.code === "ERR_RUN_PROVENANCE",
        ));
        assert.equal(await pathExists(sentinel), true);
        assert.equal(await pathExists(options.runDirectory), false);
      } finally {
        if (await pathExists(backup)) {
          await rm(modulePath, { force: true });
          await rename(backup, modulePath);
        }
      }
    });
  });
});

test("formal coverage is derived from the validated manifest for every selected cohort", async (t) => {
  await withTemporaryProducts(async ({ root, ...tree }) => {
    async function rejectsBeforeSpawn(name, scenarios, requiredCells = scenarios.map(({ cell }) => cell)) {
      const sentinel = join(root, `${name}-must-not-spawn`);
      for (const scenario of scenarios) {
        scenario.environment = { ...scenario.environment, SPAWN_SENTINEL: sentinel };
      }
      const options = runOptions({
        root,
        tree,
        runName: name,
        cases: [{ scenarios }],
        requiredCells,
      });
      await assert.rejects(runFormal(options), (error) => error instanceof RunModeError);
      assert.equal(await pathExists(sentinel), false);
    }

    await t.test("missing manifest endpoint", async () => {
      await rejectsBeforeSpawn("manifest-missing-rust-node", [
        scenarioFor(dualCell("legacy-node")),
        scenarioFor(dualCell("rust-standalone")),
      ]);
    });

    await t.test("wrong acceptance kind", async () => {
      const legacy = scenarioFor(dualCell("legacy-node"));
      const standalone = scenarioFor(dualCell("rust-standalone", { acceptanceKind: "product-divergence" }));
      await rejectsBeforeSpawn("manifest-wrong-acceptance", [legacy, standalone]);
    });

    await t.test("undeclared variant", async () => {
      const scenarios = ["legacy-node", "rust-standalone", "rust-node"].map((endpoint) =>
        scenarioFor(dualCell(endpoint, { variantId: "undeclared-variant" })));
      await rejectsBeforeSpawn("manifest-undeclared-variant", scenarios);
    });

    await t.test("caller requiredCells cannot enlarge coverage", async () => {
      const scenarios = ["legacy-node", "rust-standalone", "rust-node"].map((endpoint) =>
        scenarioFor(dualCell(endpoint)));
      await rejectsBeforeSpawn(
        "manifest-extra-cell",
        scenarios,
        [...scenarios.map(({ cell }) => cell), dualCell("rust-standalone", { variantId: TEST_VARIANTS[1] })],
      );
    });
  });
});

test("run provenance binds selected drivers, artifacts, source files, and the closed harness set before spawn", async (t) => {
  await withTemporaryProducts(async ({ root, ...tree }) => {
    function formalOptions(name, drivers = tree.drivers) {
      const sentinel = join(root, `${name}-must-not-spawn`);
      const scenarios = ["legacy-node", "rust-standalone", "rust-node"].map((endpoint) =>
        scenarioFor(dualCell(endpoint), { environment: { SPAWN_SENTINEL: sentinel } }));
      return {
        sentinel,
        scenarios,
        options: {
          ...runOptions({
            root,
            tree,
            runName: name,
            cases: [{ scenarios }],
            requiredCells: scenarios.map(({ cell }) => cell),
          }),
          drivers,
        },
      };
    }

    async function refreshSharedDrivers() {
      tree.artifacts = await resolveArtifacts({
        repositoryRoot: tree.repositoryRoot,
        legacyDir: tree.legacyDir,
        rustCli: tree.rustCliPath,
        nodeCli: tree.nodeCliPath,
        nativeBinding: tree.nativeBindingPath,
        formal: true,
      });
      tree.drivers = {
        "legacy-node": await createLegacyDriver({ legacyDir: tree.legacyDir }),
        "rust-standalone": await createRustStandaloneDriver({
          repositoryRoot: tree.repositoryRoot,
          rustCli: tree.artifacts.rustCli,
        }),
        "rust-node": await createRustNodeDriver({
          repositoryRoot: tree.repositoryRoot,
          nodeCli: tree.artifacts.nodeCli,
          nativeBinding: tree.artifacts.nativeBinding,
        }),
      };
    }

    await t.test("driver B cannot execute under ArtifactSet A", async () => {
      const replacementPath = join(tree.repositoryRoot, "target", "debug", "pi-other");
      await writeExecutable(replacementPath, fakeProductSource("rust-standalone", true));
      const replacementDriver = await createRustStandaloneDriver({
        repositoryRoot: tree.repositoryRoot,
        rustCli: { path: replacementPath, sha256: await sha256File(replacementPath) },
      });
      const drivers = { ...tree.drivers, "rust-standalone": replacementDriver };
      const { options, sentinel } = formalOptions("driver-artifact-mismatch", drivers);
      await assert.rejects(runFormal(options), (error) => error instanceof RunModeError);
      assert.equal(await pathExists(sentinel), false);
    });

    await t.test("artifact mutation after ArtifactSet creation is rejected before driver B starts", async () => {
      const originalArtifact = await readFile(tree.rustCliPath);
      const replacementPath = join(tree.repositoryRoot, "target", "debug", "pi-stable-driver");
      await writeExecutable(replacementPath, fakeProductSource("rust-standalone", true));
      const replacementDriver = await createRustStandaloneDriver({
        repositoryRoot: tree.repositoryRoot,
        rustCli: { path: replacementPath, sha256: await sha256File(replacementPath) },
      });
      const drivers = { ...tree.drivers, "rust-standalone": replacementDriver };
      const { options, sentinel } = formalOptions("artifact-mutated-after-set", drivers);
      try {
        await writeExecutable(tree.rustCliPath, fakeProductSource("mutated-artifact", true));
        await assert.rejects(runFormal(options), (error) => error instanceof RunModeError);
        assert.equal(await pathExists(sentinel), false);
      } finally {
        await writeExecutable(tree.rustCliPath, originalArtifact);
        await refreshSharedDrivers();
      }
    });

    await t.test("artifact mutation during preparation is rejected before every product", async () => {
      const originalArtifact = await readFile(tree.rustCliPath);
      const mutationSource = join(root, "mutated-during-prepare");
      await writeExecutable(mutationSource, fakeProductSource("mutated-during-prepare", true));
      const { options, scenarios, sentinel } = formalOptions("artifact-mutated-during-prepare");
      for (const scenario of scenarios) scenario.prepareExport = "mutatingPrepare";
      try {
        await withEnvironment({
          TEST_PREPARE_MUTATION_TARGET: tree.rustCliPath,
          TEST_PREPARE_MUTATION_SOURCE: mutationSource,
        }, () => assert.rejects(runFormal(options), (error) => error instanceof RunModeError));
        assert.equal(await pathExists(sentinel), false);
        assert.equal(await pathExists(options.runDirectory), false);
      } finally {
        await writeExecutable(tree.rustCliPath, originalArtifact);
        await refreshSharedDrivers();
      }
    });

    await t.test("tracked harness source mutation is rejected before products", async () => {
      const { options, sentinel } = formalOptions("harness-source-mutated");
      const driverPath = join(
        tree.repositoryRoot,
        "conformance",
        "legacy-pi-core",
        "drivers",
        "product.mjs",
      );
      const originalSource = await readFile(driverPath);
      try {
        await writeFile(driverPath, "export const driver = 'mutated';\n");
        await assert.rejects(runFormal(options), (error) => error instanceof RunModeError);
        assert.equal(await pathExists(sentinel), false);
      } finally {
        await writeFile(driverPath, originalSource);
      }
    });

    await t.test("incomplete concrete wrapper provenance is rejected", async () => {
      const { options, sentinel } = formalOptions("incomplete-wrapper-provenance");
      options.driverHashes = options.driverHashes.filter(({ name }) => !name.endsWith("rust-node.mjs"));
      await assert.rejects(runFormal(options), (error) => error instanceof RunModeError);
      assert.equal(await pathExists(sentinel), false);
    });

    for (const omitted of [
      "conformance/legacy-pi-core/drivers/product.mjs",
      "conformance/legacy-pi-core/drivers/run.mjs",
      TEST_PROJECTOR_PATH,
    ]) {
      await t.test(`omitted provenance ${basename(omitted)}`, async () => {
        const { options, sentinel } = formalOptions(`omitted-${basename(omitted)}`);
        options.driverHashes = options.driverHashes.filter(({ name }) => name !== omitted);
        await assert.rejects(runFormal(options), (error) => error instanceof RunModeError);
        assert.equal(await pathExists(sentinel), false);
      });
    }

    await t.test("tracked source mutation after products prevents final publication", async () => {
      const { options, scenarios, sentinel } = formalOptions("source-mutated-before-finalization");
      const sourcePath = join(
        tree.repositoryRoot,
        "conformance",
        "legacy-pi-core",
        "drivers",
        "product.mjs",
      );
      const originalSource = await readFile(sourcePath);
      for (const scenario of scenarios) scenario.projectorExport = "mutatingProjector";
      try {
        await withEnvironment({
          TEST_PROJECTOR_MUTATION_ENDPOINT: "rust-node",
          TEST_PROJECTOR_MUTATION_TARGET: sourcePath,
        }, () => assert.rejects(runFormal(options), (error) => error instanceof RunModeError));
        assert.equal(await pathExists(sentinel), true);
        assert.equal(await pathExists(options.runDirectory), false);
      } finally {
        await writeFile(sourcePath, originalSource);
      }
    });

    await t.test("extra driver identities are rejected", async () => {
      const { options, sentinel } = formalOptions("extra-driver-identity", {
        ...tree.drivers,
        unused: tree.drivers["rust-standalone"],
      });
      await assert.rejects(runFormal(options), (error) => error instanceof RunModeError);
      assert.equal(await pathExists(sentinel), false);
    });

    await t.test("repository-escaping named hashes are rejected", async () => {
      const { options, sentinel } = formalOptions("escaping-provenance-name");
      options.fixtureHashes = [{ ...options.fixtureHashes[0], name: "../provider.mjs" }];
      await assert.rejects(runFormal(options), (error) => error instanceof RunModeError);
      assert.equal(await pathExists(sentinel), false);
    });

    await t.test("ArtifactSet shape is closed before execution", async () => {
      const { options, sentinel } = formalOptions("artifact-set-extra-field");
      options.artifacts = { ...options.artifacts, unverified: true };
      await assert.rejects(runFormal(options), (error) => error instanceof RunModeError);
      assert.equal(await pathExists(sentinel), false);
    });

    await t.test("unbranded selected drivers are rejected", async () => {
      const { options, sentinel } = formalOptions("unbranded-driver");
      options.drivers = { ...options.drivers, "rust-node": { endpoint: "rust-node" } };
      await assert.rejects(runFormal(options), (error) => error instanceof RunModeError);
      assert.equal(await pathExists(sentinel), false);
    });
  });
});

test("all static cases and all prepare results are validated before the first product", async (t) => {
  await withTemporaryProducts(async ({ root, ...tree }) => {
    function invalidLaterOptions(name, mutate) {
      const sentinel = join(root, `${name}-must-not-spawn`);
      const first = ["legacy-node", "rust-standalone", "rust-node"].map((endpoint) =>
        scenarioFor(dualCell(endpoint), { environment: { SPAWN_SENTINEL: sentinel } }));
      const second = ["legacy-node", "rust-standalone", "rust-node"].map((endpoint) =>
        scenarioFor(dualCell(endpoint, { variantId: TEST_VARIANTS[1] })));
      mutate(second[2], second);
      return {
        sentinel,
        options: runOptions({
          root,
          tree,
          runName: name,
          cases: [{ scenarios: first }, { scenarios: second }],
          requiredCells: [...first, ...second].map(({ cell }) => cell),
        }),
      };
    }

    const staticCases = [
      ["invalid arguments", (scenario) => { scenario.arguments = [42]; }],
      ["invalid environment value", (scenario) => { scenario.environment = { INVALID: 42 }; }],
      ["invalid environment prototype", (scenario) => {
        scenario.environment = Object.assign(Object.create({ inherited: "value" }), { VALID: "value" });
      }],
      ["invalid stdin", (scenario) => { scenario.stdin = 42; }],
      ["invalid limit", (scenario) => { scenario.timeoutMs = -1; }],
      ["invalid signal", (scenario) => { scenario.signal = {}; }],
      ["contradictory mode flag", (scenario) => { scenario.arguments = ["--mode", "rpc"]; }],
      ["invalid projector", (scenario) => { scenario.projectorExport = 42; }],
      ["invalid projector reference", (scenario) => { scenario.projectorReference = "../projector.mjs"; }],
    ];
    for (const [name, mutate] of staticCases) {
      await t.test(name, async () => {
        const { options, sentinel } = invalidLaterOptions(`preflight-${name.replaceAll(" ", "-")}`, mutate);
        await assert.rejects(runFormal(options), (error) => error instanceof RunModeError || error instanceof ProductDriverError);
        assert.equal(await pathExists(sentinel), false);
      });
    }

    await t.test("invalid later prepare result", async () => {
      const { options, sentinel } = invalidLaterOptions("preflight-invalid-prepare", (_scenario, cohort) => {
        for (const scenario of cohort) scenario.prepareExport = "invalidPrepare";
      });
      await assert.rejects(runFormal(options));
      assert.equal(await pathExists(sentinel), false);
    });

    await t.test("caller mutation after invocation cannot change the execution snapshot", async () => {
      const sentinel = join(root, "snapshot-original-executed");
      const scenarios = ["legacy-node", "rust-standalone", "rust-node"].map((endpoint) =>
        scenarioFor(dualCell(endpoint), { environment: { SPAWN_SENTINEL: sentinel } }));
      const options = runOptions({
        root,
        tree,
        runName: "mutation-after-call",
        cases: [{ scenarios }],
        requiredCells: scenarios.map(({ cell }) => cell),
      });
      const pending = runFormal(options);
      scenarios[0].arguments.push(42);
      options.requiredCells[0].variantId = "mutated";
      delete options.drivers["rust-node"];
      options.artifacts.rust.dirty = true;
      options.manifestPath = join(root, "mutated-manifest.json");
      options.manifestSha256 = "00".repeat(32);
      options.fixtureHashes[0].sha256 = "00".repeat(32);
      const result = await pending;
      assert.deepEqual(result.cells.map(({ state }) => state), ["D", "D", "D"]);
      assert.equal(await pathExists(sentinel), true);
    });
  });
});

test("baseline regression references use the exact Task 4 grammar before execution", async (t) => {
  await withTemporaryProducts(async ({ root, ...tree }) => {
    const invalidReferences = [
      "../outside",
      "/absolute/path",
      "C:\\outside\\path",
      "conformance//test.mjs",
      "conformance/./test.mjs",
      "conformance/../test.mjs",
      "conformance/test.mjs#unsafe fragment",
      "conformance/test.mjs#safe#extra",
      "conformance/test.mjs#fragment//part",
    ];
    for (const [index, regressionReference] of invalidReferences.entries()) {
      await t.test(`invalid reference ${index + 1}`, async () => {
        const sentinel = join(root, `invalid-regression-${index + 1}.must-not-run`);
        const primary = scenarioFor(dualCell("rust-standalone"), {
          regressionReference,
          environment: { SPAWN_SENTINEL: sentinel },
        });
        const scenarios = completeBaselineScenarios(primary, {
          regressionReference,
          environment: { SPAWN_SENTINEL: sentinel },
        });
        const reviewed = await createReviewedOracle({ root, tree });
        const options = {
          ...runOptions({
            root,
            tree,
            runName: `invalid-regression-${index + 1}`,
            cases: [{ scenarios }],
            requiredCells: scenarios.map(({ cell }) => cell),
          }),
          oracle: reviewed.oracle,
        };
        await assert.rejects(
          runBaseline(options),
          (error) => error instanceof RunModeError && error.code === "ERR_RUN_REGRESSION",
        );
        assert.equal(await pathExists(sentinel), false);
        assert.equal(await pathExists(options.runDirectory), false);
      });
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

test("formal product-divergence cohorts publish P only for complete successful semantic evidence", async (t) => {
  await withTemporaryProducts(async ({ root, repositoryRoot, ...tree }) => {
    const fixtureHashes = await hashesFor(repositoryRoot, [TEST_DIVERGENCE_FIXTURE_PATH]);
    const driverHashes = await hashesFor(repositoryRoot, [
      "conformance/legacy-pi-core/drivers/product.mjs",
      "conformance/legacy-pi-core/drivers/release.mjs",
      "conformance/legacy-pi-core/drivers/run.mjs",
      "conformance/legacy-pi-core/drivers/rust-standalone.mjs",
      TEST_DIVERGENCE_PROJECTOR_PATH,
    ]);

    async function runCase(name, overrides = {}) {
      const scenario = productDivergenceScenario(overrides);
      const options = {
        ...runOptions({
          root,
          tree: { ...tree, repositoryRoot },
          runName: name,
          cases: [{ scenarios: [scenario] }],
          requiredCells: [scenario.cell],
        }),
        fixtureHashes,
        driverHashes,
      };
      return runFormal(options);
    }

    await t.test("P", async () => {
      const result = await runCase("formal-product-divergence-p");
      assert.deepEqual(result.cells.map(({ state }) => state), ["P"]);
      assert.deepEqual(result.cells[0].disposition, {
        kind: "product-divergence",
        divergenceReference: "docs/superpowers/specs/2026-11-28-legacy-pi-core-scenario-conformance-design.md#c12-packaging-and-host-selection",
      });
      assert.equal(result.index.counts.byState.P, 1);
    });

    await t.test("semantic failure", async () => {
      const result = await runCase("formal-product-divergence-semantic-failure", {
        environment: { SEMANTIC_VALUE: "semantic-failure" },
      });
      assert.deepEqual(result.cells.map(({ state }) => state), ["Failed"]);
      assert.equal(result.index.counts.byState.Failed, 1);
    });

    await t.test("missing explicit success", async () => {
      const result = await runCase("formal-product-divergence-missing-success", {
        environment: { SEMANTIC_VALUE: "missing-success" },
      });
      assert.deepEqual(result.cells.map(({ state }) => state), ["Failed"]);
      assert.equal(result.index.counts.byState.Failed, 1);
    });

    await t.test("matching regression coverage", async () => {
      const result = await runCase("formal-product-divergence-regression-covered", {
        environment: { SEMANTIC_VALUE: "regression-covered" },
      });
      assert.deepEqual(result.cells.map(({ state }) => state), ["P"]);
      assert.equal(result.index.counts.byState.P, 1);
    });

    await t.test("mismatched regression coverage", async () => {
      const result = await runCase("formal-product-divergence-regression-mismatch", {
        environment: { SEMANTIC_VALUE: "regression-mismatch" },
      });
      assert.deepEqual(result.cells.map(({ state }) => state), ["Failed"]);
      assert.equal(result.index.counts.byState.Failed, 1);
    });

    await t.test("process failure", async () => {
      const result = await runCase("formal-product-divergence-process-failure", {
        environment: { FIXTURE_BEHAVIOR: "nonzero" },
      });
      assert.deepEqual(result.cells.map(({ state }) => state), ["Failed"]);
      assert.equal(result.index.counts.byState.Failed, 1);
    });

    await t.test("blocked process", async () => {
      const result = await runCase("formal-product-divergence-blocked", {
        environment: { FIXTURE_BEHAVIOR: "timeout" },
        timeoutMs: 50,
      });
      assert.deepEqual(result.cells.map(({ state }) => state), ["Blocked"]);
      assert.equal(result.index.counts.byState.Blocked, 1);
    });
  });
});

test("formal sequence publication preserves raw evidence for each execution", async () => {
  await withTemporaryProducts(async ({ root, repositoryRoot, ...tree }) => {
    const fixtureHashes = await hashesFor(repositoryRoot, [TEST_DIVERGENCE_FIXTURE_PATH]);
    const driverHashes = await hashesFor(repositoryRoot, [
      "conformance/legacy-pi-core/drivers/product.mjs",
      "conformance/legacy-pi-core/drivers/release.mjs",
      "conformance/legacy-pi-core/drivers/run.mjs",
      "conformance/legacy-pi-core/drivers/rust-standalone.mjs",
      TEST_DIVERGENCE_PROJECTOR_PATH,
    ]);
    const scenario = productDivergenceScenario({
      prepareExport: "sequencePrepare",
      projectorExport: "sequenceProductDivergenceProjector",
    });
    const options = {
      ...runOptions({
        root,
        tree: { ...tree, repositoryRoot },
        runName: "formal-sequence-raw-evidence",
        cases: [{ scenarios: [scenario] }],
        requiredCells: [scenario.cell],
      }),
      fixtureHashes,
      driverHashes,
    };

    const result = await runFormal(options);
    assert.deepEqual(result.cells.map(({ state }) => state), ["P"]);
    const raw = result.cells[0].evidence.raw;
    assert.deepEqual(raw.map(({ kind }) => kind).sort(), [
      "driver-identity",
      "execution-1-stderr",
      "execution-1-stdout",
      "execution-2-stderr",
      "execution-2-stdout",
      "process-result",
      "stderr",
      "stdout",
    ]);
    assert.equal(new Set(raw.map(({ path }) => path)).size, raw.length);
    const markers = await Promise.all([1, 2].map(async (index) => {
      const reference = raw.find(({ kind }) => kind === `execution-${index}-stdout`);
      return JSON.parse(await readFile(join(options.runDirectory, reference.path), "utf8")).env.marker;
    }));
    assert.deepEqual(markers, ["first-execution", "second-execution"]);
    for (const index of [1, 2]) {
      const reference = raw.find(({ kind }) => kind === `execution-${index}-stderr`);
      assert.deepEqual(await readFile(join(options.runDirectory, reference.path)), Buffer.alloc(0));
    }
  });
});

test("formal sequence classification distinguishes failure from unavailable output", async (t) => {
  await withTemporaryProducts(async ({ root, repositoryRoot, ...tree }) => {
    const fixtureHashes = await hashesFor(repositoryRoot, [TEST_DIVERGENCE_FIXTURE_PATH]);
    const driverHashes = await hashesFor(repositoryRoot, [
      "conformance/legacy-pi-core/drivers/product.mjs",
      "conformance/legacy-pi-core/drivers/release.mjs",
      "conformance/legacy-pi-core/drivers/run.mjs",
      "conformance/legacy-pi-core/drivers/rust-standalone.mjs",
      TEST_DIVERGENCE_PROJECTOR_PATH,
    ]);

    async function runCase(name, prepareExport) {
      const scenario = productDivergenceScenario({
        prepareExport,
        projectorExport: "statusProductDivergenceProjector",
      });
      return runFormal({
        ...runOptions({
          root,
          tree: { ...tree, repositoryRoot },
          runName: name,
          cases: [{ scenarios: [scenario] }],
          requiredCells: [scenario.cell],
        }),
        fixtureHashes,
        driverHashes,
      });
    }

    await t.test("first nonzero execution is Failed", async () => {
      const result = await runCase("formal-sequence-first-nonzero", "sequenceFirstNonzeroPrepare");
      assert.deepEqual(result.cells.map(({ state }) => state), ["Failed"]);
      assert.equal(result.index.counts.byState.Failed, 1);
    });

    for (const [name, prepareExport] of [
      ["timeout", "sequenceFirstTimeoutPrepare"],
      ["truncation", "sequenceFirstTruncationPrepare"],
    ]) {
      await t.test(`first ${name} execution is Blocked`, async () => {
        const result = await runCase(`formal-sequence-first-${name}`, prepareExport);
        assert.deepEqual(result.cells.map(({ state }) => state), ["Blocked"]);
        assert.equal(result.index.counts.byState.Blocked, 1);
      });
    }
  });
});

test("final run publication is atomic across receipt, index, and destination races", async (t) => {
  await withTemporaryProducts(async ({ root, ...tree }) => {
    async function injectedRun(name, action) {
      const runDirectory = join(root, name);
      const scenarios = ["legacy-node", "rust-standalone", "rust-node"].map((endpoint) =>
        scenarioFor(dualCell(endpoint), { projectorExport: "publicationProjector" }));
      const options = {
        ...runOptions({
          root,
          tree,
          runName: name,
          cases: [{ scenarios }],
          requiredCells: scenarios.map(({ cell }) => cell),
        }),
        runDirectory,
      };
      const receiptCell = scenarios[1].cell;
      const receiptName = `${[receiptCell.scenarioId, receiptCell.variantId, receiptCell.endpoint, receiptCell.platform]
        .map((value) => encodeURIComponent(value))
        .join("--")}.json`;
      await withEnvironment({
        TEST_PUBLICATION_FINAL: runDirectory,
        TEST_PUBLICATION_ACTION: action,
        TEST_PUBLICATION_RECEIPT: receiptName,
      }, () => assert.rejects(runFormal(options)));
      return { options, runDirectory };
    }

    await t.test("later receipt failure", async () => {
      const { options, runDirectory } = await injectedRun("atomic-receipt-failure", "receipt");
      assert.equal(await pathExists(runDirectory), false);
      assert.equal(await pathExists(options.sandboxRoot), false);
    });

    await t.test("index finalization failure", async () => {
      const { runDirectory } = await injectedRun("atomic-index-failure", "index");
      assert.equal(await pathExists(runDirectory), false);
    });

    await t.test("final destination race", async () => {
      const { runDirectory } = await injectedRun("atomic-final-race", "final");
      assert.equal(await readFile(join(runDirectory, "external-owner"), "utf8"), "external\n");
      assert.deepEqual(await listFiles(runDirectory), ["external-owner"]);
    });
  });
});

test("publication faults reject substituted stages and surface sanitized cleanup failures", async (t) => {
  for (const fault of [
    "stage-symlink",
    "stage-directory",
    "lock-close",
    "lock-unlink",
    "stage-remove",
    "directory-open",
    "stage-sync",
    "final-rename",
    "parent-sync",
  ]) {
    await t.test(fault, async () => {
      await withTemporaryProducts(async ({ root, ...tree }) => {
        const { child, runDirectory } = await runPublicationFaultProbe({ root, tree, fault });
        assert.notEqual(child.code ?? 0, 0, `${child.stderr ?? ""}${child.stdout ?? ""}`);
        assert.equal(await pathExists(runDirectory), false);
        const diagnostic = `${child.stderr ?? ""}${child.stdout ?? ""}`;
        assert.doesNotMatch(diagnostic, new RegExp(root.replaceAll("\\", "\\\\"), "u"));
        assert.doesNotMatch(diagnostic, /fake-credential-must-stay-in-child-env/u);
        if (["lock-close", "lock-unlink", "stage-remove"].includes(fault)) {
          assert.match(diagnostic, /cleanup/i);
        } else {
          assert.match(
            diagnostic,
            /publication|published|staged run directory|synchronization|atomically|failed closed/i,
          );
        }
      });
    });
  }
});

test("reviewed captures bind canonical mode descriptors, comparison contracts, and exact cohorts", async (t) => {
  await withTemporaryProducts(async ({ root, ...tree }) => {
    async function rejectedCapture(name, mutateCapture) {
      const reviewed = await createReviewedOracle({ root, tree, path: `${name}/legacy.json` });
      mutateCapture(reviewed.capture);
      await writeFile(reviewed.oraclePath, `${JSON.stringify(reviewed.capture, null, 2)}\n`);
      reviewed.oracle.sha256 = await sha256File(reviewed.oraclePath);
      const sentinel = join(root, `${name}-must-not-spawn`);
      const candidate = scenarioFor(dualCell("rust-standalone"), {
        environment: { SPAWN_SENTINEL: sentinel },
      });
      const options = {
        ...runOptions({
          root,
          tree,
          runName: `capture-contract-${name}`,
          cases: [{ scenarios: [candidate] }],
          requiredCells: [candidate.cell],
        }),
        oracle: reviewed.oracle,
      };
      await assert.rejects(runBaseline(options), (error) => error instanceof RunModeError);
      assert.equal(await pathExists(sentinel), false);
    }

    for (const mode of ["print", "json", "rpc"]) {
      await t.test(`canonical ${mode} capture`, async () => {
        const reviewed = await createReviewedOracle({
          root,
          tree,
          mode,
          path: `canonical-${mode}/legacy.json`,
        });
        const candidate = scenarioFor(dualCell("rust-standalone"), { mode });
        const scenarios = completeBaselineScenarios(candidate);
        const result = await runBaseline({
          ...runOptions({
            root,
            tree,
            runName: `capture-contract-canonical-${mode}`,
            cases: [{ scenarios }],
            requiredCells: scenarios.map(({ cell }) => cell),
          }),
          oracle: reviewed.oracle,
        });
        assert.deepEqual(result.cells.map(({ state }) => state), ["R", "R"]);
      });
    }

    await t.test("wrong protocol for json mode", () =>
      rejectedCapture("wrong-protocol", (capture) => {
        capture.captures[0].protocol = "jsonl-rpc";
        capture.captures[0].presentation = "rpc";
      }));

    await t.test("missing comparison contract", () =>
      rejectedCapture("missing-comparison-contract", () => {}));

    await t.test("changed comparison contract", () =>
      rejectedCapture("changed-comparison-contract", (capture) => {
        capture.captures[0].comparisonContract = { contract: "different" };
      }));

    await t.test("mismatched normalizer context", () =>
      rejectedCapture("mismatched-normalizer-context", (capture) => {
        capture.captures[0].normalizerContext = { replacements: { timestamps: [] } };
      }));

    await t.test("extra cohort", () =>
      rejectedCapture("extra-cohort", (capture) => {
        capture.captures.push({
          ...capture.captures[0],
          cell: dualCell("legacy-node", { variantId: TEST_VARIANTS[1] }),
        });
      }));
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
        TEST_SCENARIO_ID,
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

test("CLI scenario factory rejects module replacement during verified import", async (t) => {
  for (const kind of ["same-byte", "different-content"]) {
    await t.test(kind, async () => {
      await withTemporaryProducts(async ({ root, ...tree }) => {
        const modulePath = join(tree.repositoryRoot, ...TEST_PROJECTOR_PATH.split("/"));
        const replacement = join(root, `cli-scenario-${kind}.replacement.mjs`);
        const backup = join(root, `cli-scenario-${kind}.original.mjs`);
        const sentinel = join(root, `cli-scenario-${kind}.must-not-run`);
        const runDirectory = join(root, `cli-scenario-${kind}-run`);
        if (kind === "same-byte") {
          await writeSameByteReplacement(modulePath, replacement);
        } else {
          await writeFile(replacement, `${await readFile(modulePath, "utf8")}\n// different replacement\n`);
        }
        try {
          const execution = await execFileAsync(
            process.execPath,
            [
              tree.cliRunPath,
              "formal",
              "--manifest",
              tree.manifestPath,
              "--legacy-dir",
              tree.legacyDir,
              "--rust-cli",
              tree.rustCliPath,
              "--node-cli",
              tree.nodeCliPath,
              "--native-binding",
              tree.nativeBindingPath,
              "--scenario",
              TEST_SCENARIO_ID,
              "--receipt-dir",
              runDirectory,
            ],
            {
              cwd: tree.repositoryRoot,
              env: {
                ...process.env,
                PI_RS_NATIVE_BINDING: undefined,
                TEST_RUST_SENTINEL: sentinel,
                TEST_SCENARIO_REPLACE_DURING_IMPORT: "1",
                TEST_SCENARIO_REPLACE_TARGET: modulePath,
                TEST_SCENARIO_REPLACEMENT: replacement,
                TEST_SCENARIO_REPLACE_BACKUP: backup,
              },
              encoding: "utf8",
            },
          ).catch((error) => error);
          assert.notEqual(execution.code ?? 0, 0);
          assert.equal(await pathExists(sentinel), false);
          assert.equal(await pathExists(runDirectory), false);
        } finally {
          if (await pathExists(backup)) {
            await rm(modulePath, { force: true });
            await rename(backup, modulePath);
          }
        }
      });
    });
  }
});

test("baseline CLI reaches Rust execution without constructing the Legacy bundle", async () => {
  await withTemporaryProducts(async ({ root, ...tree }) => {
    const baselineRoot = join(
      tree.repositoryRoot,
      "conformance",
      "legacy-pi-core",
      "baselines",
    );
    const reviewed = await createReviewedOracle({
      root,
      tree,
      baselineRoot,
      path: `${TEST_SCENARIO_ID}/cli/legacy.json`,
    });
    for (const variantId of ["environment-fake-credentials", "stored-fake-credentials"]) {
      reviewed.capture.captures.push({
        ...structuredClone(reviewed.capture.captures[0]),
        cell: dualCell("legacy-node", { variantId }),
      });
    }
    await writeFile(reviewed.oraclePath, `${JSON.stringify(reviewed.capture, null, 2)}\n`);
    reviewed.oracle.sha256 = await sha256File(reviewed.oraclePath);
    await rm(tree.legacyCliPath, { force: true });
    const sentinel = join(root, "cli-rust-started");
    const runDirectory = join(root, "cli-baseline-run");
    const execution = await execFileAsync(
      process.execPath,
      [
        tree.cliRunPath,
        "baseline",
        "--manifest",
        tree.manifestPath,
        "--legacy-dir",
        tree.legacyDir,
        "--rust-cli",
        tree.rustCliPath,
        "--node-cli",
        tree.nodeCliPath,
        "--native-binding",
        tree.nativeBindingPath,
        "--scenario",
        TEST_SCENARIO_ID,
        "--receipt-dir",
        runDirectory,
      ],
      {
        env: {
          ...process.env,
          PI_RS_NATIVE_BINDING: undefined,
          TEST_ORACLE_PATH: reviewed.oracle.path,
          TEST_ORACLE_SHA256: reviewed.oracle.sha256,
          TEST_RUST_SENTINEL: sentinel,
        },
        encoding: "utf8",
      },
    );
    const result = JSON.parse(execution.stdout.trim());
    assert.equal(result.cells.length, 6);
    assert.equal(result.cells.every(({ state }) => state === "R"), true);
    assert.equal(await pathExists(sentinel), true);
    assert.equal(await pathExists(tree.legacyCliPath), false);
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
    const scenarios = completeBaselineScenarios(scenario);
    const options = {
      ...runOptions({
        root,
        tree,
        runName: "immutable-result",
        cases: [{ scenarios }],
        requiredCells: scenarios.map(({ cell }) => cell),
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
