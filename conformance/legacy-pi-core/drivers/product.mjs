import { constants } from "node:fs";
import { access, lstat, realpath } from "node:fs/promises";
import { isAbsolute, relative, resolve, sep } from "node:path";

import { sha256File } from "./artifacts.mjs";
import {
  ProcessCancelledError,
  ProcessRegistry,
  ProcessSpawnError,
  ProcessTimeoutError,
  runBounded,
} from "./process-registry.mjs";

const PRODUCT_ENDPOINTS = new Set(["legacy-node", "rust-standalone", "rust-node"]);
const PRODUCT_MODES = new Set(["print", "json", "rpc", "tui"]);
const HOST_PLATFORM = process.platform === "darwin"
  ? "macos"
  : process.platform === "win32"
    ? "windows"
    : "linux";
const MODE_DESCRIPTORS = Object.freeze({
  print: Object.freeze({ flags: Object.freeze(["--print"]), protocol: "text", presentation: "print" }),
  json: Object.freeze({ flags: Object.freeze(["--mode", "json"]), protocol: "ndjson", presentation: "json" }),
  rpc: Object.freeze({ flags: Object.freeze(["--mode", "rpc"]), protocol: "jsonl-rpc", presentation: "rpc" }),
});
const PROTECTED_ENVIRONMENT_KEYS = new Set([
  "PATH",
  "NODE_OPTIONS",
  "NODE_PATH",
  "PI_RS_NATIVE_BINDING",
  "HOME",
  "USERPROFILE",
  "PWD",
  "PI_AGENT_DIR",
  "TEMP",
  "TMP",
  "TMPDIR",
  "LD_PRELOAD",
  "LD_LIBRARY_PATH",
  "DYLD_INSERT_LIBRARIES",
  "DYLD_LIBRARY_PATH",
  "DYLD_FALLBACK_LIBRARY_PATH",
]);
const SECRET_ENVIRONMENT_KEY = /(?:API[_-]?KEY|TOKEN|SECRET|PASSWORD|CREDENTIAL)/iu;
const MODE_ARGUMENT = /^(?:-p|--print|--json|--acp|--mode(?:=.*)?)$/u;
const SECRET_ARGUMENT = /^(?:--api-key|--token|--secret|--password)(?:=.*)?$/iu;
const SHA256_PATTERN = /^[0-9a-f]{64}$/u;
const driverDetails = new WeakMap();

export class ProductDriverError extends Error {
  constructor(code, message, options) {
    super(message, options);
    this.name = "ProductDriverError";
    this.code = code;
  }
}

function fail(code, message, cause) {
  throw new ProductDriverError(code, message, cause === undefined ? undefined : { cause });
}

function isPlainObject(value) {
  if (value === null || typeof value !== "object" || Array.isArray(value)) return false;
  const prototype = Object.getPrototypeOf(value);
  return prototype === Object.prototype || prototype === null;
}

function isContained(root, candidate) {
  const child = relative(root, candidate);
  return child === "" || (!isAbsolute(child) && child !== ".." && !child.startsWith(`..${sep}`));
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

function copyJson(value, label) {
  const seen = new Set();
  function copy(current) {
    if (current === null || typeof current === "string" || typeof current === "boolean") return current;
    if (typeof current === "number" && Number.isFinite(current)) return current;
    if (typeof current !== "object" || seen.has(current)) {
      fail("ERR_PRODUCT_INPUT", `${label} must contain independent JSON data`);
    }
    seen.add(current);
    if (Array.isArray(current)) return current.map(copy);
    if (!isPlainObject(current)) fail("ERR_PRODUCT_INPUT", `${label} must contain JSON objects`);
    return Object.fromEntries(Object.keys(current).map((key) => [key, copy(current[key])]));
  }
  return copy(value);
}

async function canonicalDirectory(path, label) {
  if (typeof path !== "string" || !isAbsolute(path)) {
    fail("ERR_PRODUCT_PATH", `${label} must be an absolute canonical directory`);
  }
  let canonical;
  let status;
  try {
    canonical = await realpath(path);
    status = await lstat(path);
  } catch (error) {
    fail("ERR_PRODUCT_PATH", `${label} is unavailable`, error);
  }
  if (canonical !== resolve(path) || status.isSymbolicLink() || !status.isDirectory()) {
    fail("ERR_PRODUCT_PATH", `${label} must be an absolute canonical directory`);
  }
  return canonical;
}

async function assertNoSymlinkComponents(root, path, label) {
  const child = relative(root, path);
  if (!isContained(root, path) || child === "") {
    fail("ERR_PRODUCT_PATH", `${label} must stay within its verified source root`);
  }
  let current = root;
  for (const component of child.split(sep)) {
    current = resolve(current, component);
    let status;
    try {
      status = await lstat(current);
    } catch (error) {
      fail("ERR_PRODUCT_PATH", `${label} is unavailable`, error);
    }
    if (status.isSymbolicLink()) {
      fail("ERR_PRODUCT_PATH", `${label} cannot use symlinked path components`);
    }
  }
}

async function verifyArtifact(root, artifact, label, executable, computeHash = false) {
  if (!isPlainObject(artifact) || typeof artifact.path !== "string" || !isAbsolute(artifact.path)) {
    fail("ERR_PRODUCT_PATH", `${label} must be an explicit absolute artifact`);
  }
  if (!computeHash && (typeof artifact.sha256 !== "string" || !SHA256_PATTERN.test(artifact.sha256))) {
    fail("ERR_PRODUCT_INTEGRITY", `${label} must include a lowercase SHA-256 digest`);
  }
  const requested = resolve(artifact.path);
  let canonical;
  try {
    canonical = await realpath(requested);
  } catch (error) {
    fail("ERR_PRODUCT_PATH", `${label} is unavailable`, error);
  }
  if (canonical !== requested || !isContained(root, canonical)) {
    fail("ERR_PRODUCT_PATH", `${label} must be canonical and component-contained`);
  }
  await assertNoSymlinkComponents(root, canonical, label);
  let status;
  try {
    status = await lstat(canonical);
  } catch (error) {
    fail("ERR_PRODUCT_PATH", `${label} is unavailable`, error);
  }
  if (!status.isFile() || status.isSymbolicLink()) {
    fail("ERR_PRODUCT_PATH", `${label} must be a regular non-symlink file`);
  }
  if (executable && process.platform !== "win32") {
    try {
      await access(canonical, constants.X_OK);
    } catch (error) {
      fail("ERR_PRODUCT_PATH", `${label} must be executable`, error);
    }
  }
  const digest = await sha256File(canonical);
  const expected = computeHash ? digest : artifact.sha256;
  if (digest !== expected) fail("ERR_PRODUCT_INTEGRITY", `${label} does not match its verified digest`);
  await assertNoSymlinkComponents(root, canonical, label);
  return Object.freeze({ path: canonical, sha256: expected });
}

async function verifyNodeRuntime() {
  if (!isAbsolute(process.execPath)) fail("ERR_PRODUCT_PATH", "Node runtime must be absolute");
  let canonical;
  let status;
  try {
    canonical = await realpath(process.execPath);
    status = await lstat(canonical);
  } catch (error) {
    fail("ERR_PRODUCT_PATH", "Node runtime is unavailable", error);
  }
  if (!status.isFile()) fail("ERR_PRODUCT_PATH", "Node runtime must be a regular file");
  return canonical;
}

/**
 * Construct one opaque, immutable product driver after verifying its concrete artifacts.
 * This is exported only for the three concrete driver modules.
 */
export async function createProductDriver(configuration) {
  if (!isPlainObject(configuration)) fail("ERR_PRODUCT_INPUT", "Product driver configuration must be an object");
  const { endpoint, sourceRoot, launch, artifact, script, binding, publicArgvPrefix } = configuration;
  if (!PRODUCT_ENDPOINTS.has(endpoint)) fail("ERR_PRODUCT_ENDPOINT", "Product driver endpoint is unsupported");
  if (launch !== "direct" && launch !== "node") fail("ERR_PRODUCT_INPUT", "Product driver launch kind is unsupported");
  if (!Array.isArray(publicArgvPrefix) || publicArgvPrefix.some((value) => typeof value !== "string")) {
    fail("ERR_PRODUCT_INPUT", "Product driver argv identity must be a string array");
  }
  const root = await canonicalDirectory(sourceRoot, "Product source root");
  const nodeRuntime = launch === "node" ? await verifyNodeRuntime() : undefined;
  const verifiedArtifact = artifact === undefined
    ? undefined
    : await verifyArtifact(root, artifact, "Product executable", launch === "direct", false);
  const verifiedScript = script === undefined
    ? undefined
    : await verifyArtifact(
        await canonicalDirectory(script.root ?? root, "Product script root"),
        script,
        "Product script",
        false,
        script.sha256 === undefined,
      );
  const verifiedBinding = binding === undefined
    ? undefined
    : await verifyArtifact(root, binding, "Native binding", false, false);

  if (launch === "direct" && verifiedArtifact === undefined) {
    fail("ERR_PRODUCT_INPUT", "Direct product drivers require an executable artifact");
  }
  if (launch === "node" && verifiedScript === undefined) {
    fail("ERR_PRODUCT_INPUT", "Node product drivers require a script artifact");
  }
  if ((endpoint === "rust-node") !== (verifiedBinding !== undefined)) {
    fail("ERR_PRODUCT_INPUT", "Only the rust-node driver owns a native binding");
  }

  const driver = Object.freeze({ endpoint });
  driverDetails.set(driver, Object.freeze({
    endpoint,
    launch,
    root,
    nodeRuntime,
    artifact: verifiedArtifact,
    script: verifiedScript,
    binding: verifiedBinding,
    publicArgvPrefix: Object.freeze([...publicArgvPrefix]),
  }));
  return driver;
}

async function reverifyDriver(details) {
  if (details.launch === "direct") {
    await verifyArtifact(details.root, details.artifact, "Product executable", true, false);
  } else {
    const scriptRoot = details.endpoint === "rust-node"
      ? resolve(details.root, "packages", "pi")
      : details.root;
    await verifyArtifact(scriptRoot, details.script, "Product script", false, false);
    await verifyNodeRuntime();
  }
  if (details.binding !== undefined) {
    await verifyArtifact(details.root, details.binding, "Native binding", false, false);
  }
}

function copyCell(value) {
  if (!isPlainObject(value)) fail("ERR_PRODUCT_INPUT", "Scenario cell must be an object");
  const allowed = ["scenarioId", "variantId", "endpoint", "platform", "acceptanceKind"];
  const keys = Object.keys(value);
  if (keys.some((key) => !allowed.includes(key)) || allowed.some((key) => !Object.hasOwn(value, key))) {
    fail("ERR_PRODUCT_INPUT", "Scenario cell must use the canonical closed shape");
  }
  for (const key of ["scenarioId", "variantId", "endpoint", "platform", "acceptanceKind"]) {
    if (typeof value[key] !== "string" || value[key].length === 0) {
      fail("ERR_PRODUCT_INPUT", `Scenario cell ${key} must be a non-empty string`);
    }
  }
  return Object.freeze(Object.fromEntries(allowed.map((key) => [key, value[key]])));
}

function copyArguments(value) {
  if (value === undefined) return [];
  if (!Array.isArray(value) || value.some((entry) => typeof entry !== "string")) {
    fail("ERR_PRODUCT_INPUT", "Scenario arguments must be a string array");
  }
  const copied = [...value];
  for (let index = 0; index < copied.length; index += 1) {
    const argument = copied[index];
    if (MODE_ARGUMENT.test(argument) || argument === "--mode" || (index > 0 && copied[index - 1] === "--mode")) {
      fail("ERR_PRODUCT_MODE_ARGUMENT", "Scenario arguments cannot override the selected product mode");
    }
    if (SECRET_ARGUMENT.test(argument)) {
      fail("ERR_PRODUCT_INPUT", "Credentials must be supplied through the isolated child environment");
    }
  }
  return copied;
}

function copyEnvironment(value, sandboxEnvironment) {
  if (value === undefined) return Object.create(null);
  if (!isPlainObject(value)) fail("ERR_PRODUCT_INPUT", "Scenario environment must be an object");
  const sandboxKeys = new Set(Object.keys(sandboxEnvironment).map((key) => key.toUpperCase()));
  const copied = Object.create(null);
  for (const key of Object.keys(value).sort(codeUnitCompare)) {
    const normalized = key.toUpperCase();
    if (PROTECTED_ENVIRONMENT_KEYS.has(normalized) || sandboxKeys.has(normalized)) {
      fail("ERR_PRODUCT_ENVIRONMENT", "Scenario environment cannot override sandbox or runtime ownership");
    }
    if (typeof value[key] !== "string") {
      fail("ERR_PRODUCT_INPUT", "Scenario environment values must be strings");
    }
    copied[key] = value[key];
  }
  return copied;
}

function copyInput(value) {
  if (value === undefined) return undefined;
  if (typeof value === "string") return value;
  if (value instanceof Uint8Array) return Buffer.from(value);
  fail("ERR_PRODUCT_INPUT", "Scenario stdin must be a string or Uint8Array");
}

function copyLimit(value, label, defaultValue) {
  const selected = value ?? defaultValue;
  if (!Number.isSafeInteger(selected) || selected < 0) {
    fail("ERR_PRODUCT_INPUT", `${label} must be a non-negative safe integer`);
  }
  return selected;
}

function scenarioSnapshot(scenario, sandboxEnvironment) {
  if (!isPlainObject(scenario)) fail("ERR_PRODUCT_INPUT", "Product scenario must be an object");
  const cell = copyCell(scenario.cell);
  if (!PRODUCT_MODES.has(scenario.mode)) fail("ERR_PRODUCT_MODE", "Product scenario mode is unsupported");
  return {
    cell,
    mode: scenario.mode,
    arguments: copyArguments(scenario.arguments),
    environment: copyEnvironment(scenario.environment, sandboxEnvironment),
    stdin: copyInput(scenario.stdin),
    timeoutMs: copyLimit(scenario.timeoutMs, "Scenario timeoutMs", 30_000),
    maxOutputBytes: copyLimit(scenario.maxOutputBytes, "Scenario maxOutputBytes", 1024 * 1024),
    signal: scenario.signal,
    prepare: scenario.prepare,
  };
}

function mergePrepared(snapshot, prepared, sandboxEnvironment) {
  if (prepared === undefined) return snapshot;
  if (!isPlainObject(prepared)) fail("ERR_PRODUCT_INPUT", "Scenario prepare() must return an object");
  const allowed = new Set(["arguments", "environment", "stdin", "timeoutMs", "maxOutputBytes", "signal"]);
  const extra = Object.keys(prepared).find((key) => !allowed.has(key));
  if (extra !== undefined) fail("ERR_PRODUCT_INPUT", "Scenario prepare() returned an unsupported field");
  return {
    ...snapshot,
    arguments: prepared.arguments === undefined
      ? snapshot.arguments
      : [...snapshot.arguments, ...copyArguments(prepared.arguments)],
    environment: prepared.environment === undefined
      ? snapshot.environment
      : Object.assign(
          Object.create(null),
          snapshot.environment,
          copyEnvironment(prepared.environment, sandboxEnvironment),
        ),
    stdin: prepared.stdin === undefined ? snapshot.stdin : copyInput(prepared.stdin),
    timeoutMs: prepared.timeoutMs === undefined
      ? snapshot.timeoutMs
      : copyLimit(prepared.timeoutMs, "Prepared timeoutMs", snapshot.timeoutMs),
    maxOutputBytes: prepared.maxOutputBytes === undefined
      ? snapshot.maxOutputBytes
      : copyLimit(prepared.maxOutputBytes, "Prepared maxOutputBytes", snapshot.maxOutputBytes),
    signal: prepared.signal ?? snapshot.signal,
  };
}

function resultFromBounded(details, snapshot, bounded, status) {
  const descriptor = MODE_DESCRIPTORS[snapshot.mode];
  const outcome = status === "exited"
    ? { status, exitCode: bounded.exitCode, signal: bounded.signal }
    : { status, exitCode: bounded.exitCode, signal: bounded.signal };
  const result = {
    schemaVersion: 1,
    kind: "product-result",
    endpoint: details.endpoint,
    mode: snapshot.mode,
    protocol: descriptor.protocol,
    presentation: descriptor.presentation,
    argv: [...details.publicArgvPrefix, ...descriptor.flags, ...snapshot.arguments],
    cwd: "scenario-cwd",
    stdinBytes: snapshot.stdin === undefined ? 0 : Buffer.byteLength(snapshot.stdin),
    outcome,
    stdout: bounded.stdout,
    stderr: bounded.stderr,
    stdoutBytes: bounded.stdoutBytes,
    stderrBytes: bounded.stderrBytes,
    stdoutTruncated: bounded.stdoutTruncated,
    stderrTruncated: bounded.stderrTruncated,
    timing: { ...bounded.timing },
  };
  return deepFreeze(result);
}

function assertNoSecretOutput(snapshot, result) {
  const protectedValues = Object.entries(snapshot.environment)
    .filter(([key, value]) => SECRET_ENVIRONMENT_KEY.test(key) && value.length > 0)
    .map(([, value]) => value);
  if (protectedValues.some((value) => result.stdout.includes(value) || result.stderr.includes(value))) {
    fail("ERR_PRODUCT_SECRET", "Product output contained a protected child-environment value");
  }
}

/**
 * Execute one real product endpoint through its verified concrete driver.
 */
export async function runProductScenario(driver, scenario, sandbox, registry) {
  const details = driverDetails.get(driver);
  if (details === undefined) fail("ERR_PRODUCT_INPUT", "Product driver was not constructed by this harness");
  if (!isPlainObject(sandbox) || typeof sandbox.cwd !== "string" || !isAbsolute(sandbox.cwd)) {
    fail("ERR_PRODUCT_INPUT", "Scenario sandbox must provide an absolute cwd");
  }
  if (!isPlainObject(sandbox.env)) fail("ERR_PRODUCT_INPUT", "Scenario sandbox must provide an environment object");
  if (!(registry instanceof ProcessRegistry)) {
    fail("ERR_PRODUCT_INPUT", "Product execution requires the supplied ProcessRegistry");
  }

  let snapshot = scenarioSnapshot(scenario, sandbox.env);
  if (snapshot.cell.endpoint !== details.endpoint) {
    fail("ERR_PRODUCT_ENDPOINT", "Scenario cell endpoint does not match the concrete product driver");
  }
  if (snapshot.cell.platform !== HOST_PLATFORM) {
    fail("ERR_PRODUCT_PLATFORM", "Scenario cell platform does not match the current host");
  }
  if (snapshot.mode === "tui") {
    fail("ERR_PRODUCT_TRANSPORT", "TUI mode requires a reviewed PTY or ConPTY transport");
  }
  if (snapshot.prepare !== undefined) {
    if (typeof snapshot.prepare !== "function") fail("ERR_PRODUCT_INPUT", "Scenario prepare must be a function");
    snapshot = mergePrepared(
      snapshot,
      await snapshot.prepare(Object.freeze({ sandbox, registry })),
      sandbox.env,
    );
  }

  await reverifyDriver(details);
  const descriptor = MODE_DESCRIPTORS[snapshot.mode];
  const childEnvironment = Object.assign(Object.create(null), sandbox.env);
  delete childEnvironment.PI_RS_NATIVE_BINDING;
  delete childEnvironment.NODE_OPTIONS;
  delete childEnvironment.NODE_PATH;
  Object.assign(childEnvironment, snapshot.environment);
  if (details.binding !== undefined) childEnvironment.PI_RS_NATIVE_BINDING = details.binding.path;

  const command = details.launch === "direct" ? details.artifact.path : details.nodeRuntime;
  const processArguments = details.launch === "direct"
    ? [...descriptor.flags, ...snapshot.arguments]
    : [details.script.path, ...descriptor.flags, ...snapshot.arguments];
  let bounded;
  let outcome = "exited";
  try {
    bounded = await runBounded({
      command,
      args: processArguments,
      cwd: sandbox.cwd,
      env: childEnvironment,
      input: snapshot.stdin,
      timeoutMs: snapshot.timeoutMs,
      maxOutputBytes: snapshot.maxOutputBytes,
      signal: snapshot.signal,
      registry,
    });
  } catch (error) {
    if (error instanceof ProcessTimeoutError) {
      bounded = error.result;
      outcome = "timeout";
    } else if (error instanceof ProcessCancelledError) {
      bounded = error.result;
      outcome = "cancelled";
    } else if (error instanceof ProcessSpawnError) {
      fail("ERR_PRODUCT_SPAWN", "Verified product process could not be spawned", error);
    } else {
      throw error;
    }
  }
  const result = resultFromBounded(details, snapshot, bounded, outcome);
  assertNoSecretOutput(snapshot, result);
  return result;
}
