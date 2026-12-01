import { createHash } from "node:crypto";
import { constants } from "node:fs";
import { access, lstat, open, realpath } from "node:fs/promises";
import { dirname, isAbsolute, relative, resolve, sep } from "node:path";
import { StringDecoder } from "node:string_decoder";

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
export const PRODUCT_MODE_DESCRIPTORS = Object.freeze({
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
const noFollow = constants.O_NOFOLLOW ?? 0;
const driverDetails = new WeakMap();
const scenarioSnapshots = new WeakMap();
const productResultEvidence = new WeakMap();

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

async function hashStableLaunchPath(root, path, label, executable) {
  await assertNoSymlinkComponents(root, path, label);
  let handle;
  let after;
  let digest;
  try {
    handle = await open(path, constants.O_RDONLY | noFollow);
    const before = await handle.stat({ bigint: true });
    if (!before.isFile()) fail("ERR_PRODUCT_PATH", `${label} must be a regular non-symlink file`);
    if (executable && process.platform !== "win32") {
      await access(path, constants.X_OK);
    }
    const hash = createHash("sha256");
    const stream = handle.createReadStream({ autoClose: false });
    for await (const chunk of stream) hash.update(chunk);
    after = await handle.stat({ bigint: true });
    if (!sameFileIdentity(before, after)) {
      fail("ERR_PRODUCT_INTEGRITY", `${label} changed while being hashed`);
    }
    digest = hash.digest("hex");
  } catch (error) {
    if (error instanceof ProductDriverError) throw error;
    fail("ERR_PRODUCT_INTEGRITY", `${label} could not be verified stably`, error);
  } finally {
    try {
      await handle?.close();
    } catch (error) {
      fail("ERR_PRODUCT_INTEGRITY", `${label} changed at the launch boundary`, error);
    }
  }

  let canonical;
  let current;
  try {
    canonical = await realpath(path);
    current = await lstat(path, { bigint: true });
  } catch (error) {
    fail("ERR_PRODUCT_INTEGRITY", `${label} changed at the launch boundary`, error);
  }
  if (
    canonical !== path ||
    current.isSymbolicLink() ||
    !current.isFile() ||
    !sameFileIdentity(after, current)
  ) {
    fail("ERR_PRODUCT_INTEGRITY", `${label} changed at the launch boundary`);
  }
  await assertNoSymlinkComponents(root, path, label);
  if (executable && process.platform !== "win32") {
    try {
      await access(path, constants.X_OK);
    } catch (error) {
      fail("ERR_PRODUCT_PATH", `${label} must be executable`, error);
    }
  }
  return Object.freeze({ path, sha256: digest, identity: publicFileIdentity(current) });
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
  const verified = await hashStableLaunchPath(root, canonical, label, executable);
  const expected = computeHash ? verified.sha256 : artifact.sha256;
  if (verified.sha256 !== expected) {
    fail("ERR_PRODUCT_INTEGRITY", `${label} does not match its verified digest`);
  }
  return Object.freeze({ ...verified, sha256: expected });
}

async function verifyNodeRuntime(runtime) {
  const candidate = runtime?.path ?? process.execPath;
  if (!isAbsolute(candidate)) fail("ERR_PRODUCT_PATH", "Node runtime must be absolute");
  let canonical;
  try {
    canonical = await realpath(candidate);
  } catch (error) {
    fail("ERR_PRODUCT_PATH", "Node runtime is unavailable", error);
  }
  const root = await canonicalDirectory(dirname(canonical), "Node runtime root");
  const verified = await hashStableLaunchPath(root, canonical, "Node runtime", true);
  if (runtime !== undefined) {
    if (!isPlainObject(runtime) || typeof runtime.sha256 !== "string" || !SHA256_PATTERN.test(runtime.sha256)) {
      fail("ERR_PRODUCT_INTEGRITY", "Explicit Node runtime must include a lowercase SHA-256 digest");
    }
    if (verified.sha256 !== runtime.sha256) {
      fail("ERR_PRODUCT_INTEGRITY", "Node runtime does not match its verified digest");
    }
  }
  return verified;
}

/**
 * Construct one opaque, immutable product driver after verifying its concrete artifacts.
 * This is exported only for the three concrete driver modules.
 */
export async function createProductDriver(configuration) {
  if (!isPlainObject(configuration)) fail("ERR_PRODUCT_INPUT", "Product driver configuration must be an object");
  const { endpoint, sourceRoot, launch, nodeRuntime, artifact, script, binding, publicArgvPrefix } = configuration;
  if (!PRODUCT_ENDPOINTS.has(endpoint)) fail("ERR_PRODUCT_ENDPOINT", "Product driver endpoint is unsupported");
  if (launch !== "direct" && launch !== "node") fail("ERR_PRODUCT_INPUT", "Product driver launch kind is unsupported");
  if (!Array.isArray(publicArgvPrefix) || publicArgvPrefix.some((value) => typeof value !== "string")) {
    fail("ERR_PRODUCT_INPUT", "Product driver argv identity must be a string array");
  }
  const root = await canonicalDirectory(sourceRoot, "Product source root");
  if (launch !== "node" && nodeRuntime !== undefined) {
    fail("ERR_PRODUCT_INPUT", "Only Node-launched product drivers may select a runtime");
  }
  const verifiedNodeRuntime = launch === "node" ? await verifyNodeRuntime(nodeRuntime) : undefined;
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
    nodeRuntime: verifiedNodeRuntime,
    artifact: verifiedArtifact,
    script: verifiedScript,
    binding: verifiedBinding,
    publicArgvPrefix: Object.freeze([...publicArgvPrefix]),
  }));
  return driver;
}

async function reverifyDriver(details) {
  let artifact;
  let script;
  let nodeRuntime;
  if (details.launch === "direct") {
    artifact = await verifyArtifact(details.root, details.artifact, "Product executable", true, false);
  } else {
    const scriptRoot = details.endpoint === "rust-node"
      ? resolve(details.root, "packages", "pi")
      : details.root;
    script = await verifyArtifact(scriptRoot, details.script, "Product script", false, false);
    nodeRuntime = await verifyNodeRuntime(details.nodeRuntime);
  }
  let binding;
  if (details.binding !== undefined) {
    binding = await verifyArtifact(details.root, details.binding, "Native binding", false, false);
  }
  return driverIdentity({ ...details, nodeRuntime, artifact, script, binding });
}

function driverIdentity(details) {
  const copyArtifact = (artifact) => artifact === undefined
    ? undefined
    : {
        path: artifact.path,
        sha256: artifact.sha256,
        identity: { ...artifact.identity },
      };
  return deepFreeze({
    endpoint: details.endpoint,
    launch: details.launch,
    sourceRoot: details.root,
    nodeRuntime: copyArtifact(details.nodeRuntime),
    artifact: copyArtifact(details.artifact),
    script: copyArtifact(details.script),
    binding: copyArtifact(details.binding),
  });
}

function sameDriverIdentity(left, right) {
  const sameArtifact = (leftArtifact, rightArtifact) => {
    if (leftArtifact === undefined || rightArtifact === undefined) {
      return leftArtifact === rightArtifact;
    }
    return (
      leftArtifact.path === rightArtifact.path &&
      leftArtifact.sha256 === rightArtifact.sha256 &&
      Object.keys(leftArtifact.identity).every(
        (key) => leftArtifact.identity[key] === rightArtifact.identity[key],
      ) &&
      Object.keys(rightArtifact.identity).every(
        (key) => leftArtifact.identity[key] === rightArtifact.identity[key],
      )
    );
  };
  return (
    left.endpoint === right.endpoint &&
    left.launch === right.launch &&
    left.sourceRoot === right.sourceRoot &&
    sameArtifact(left.nodeRuntime, right.nodeRuntime) &&
    sameArtifact(left.artifact, right.artifact) &&
    sameArtifact(left.script, right.script) &&
    sameArtifact(left.binding, right.binding)
  );
}

function assertConstructionDriverIdentity(details, fresh) {
  if (!sameDriverIdentity(driverIdentity(details), fresh)) {
    fail("ERR_PRODUCT_INTEGRITY", "Product driver identity changed after construction");
  }
}

export function getProductDriverIdentity(driver) {
  const details = driverDetails.get(driver);
  if (details === undefined) fail("ERR_PRODUCT_INPUT", "Product driver was not constructed by this harness");
  return driverIdentity(details);
}

export async function verifyProductDriverIdentity(driver) {
  const details = driverDetails.get(driver);
  if (details === undefined) fail("ERR_PRODUCT_INPUT", "Product driver was not constructed by this harness");
  const fresh = await reverifyDriver(details);
  assertConstructionDriverIdentity(details, fresh);
  return fresh;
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

function copyRpcSteps(value, { allowControls = false } = {}) {
  if (value === undefined) return undefined;
  if (!Array.isArray(value) || value.length === 0) {
    fail("ERR_PRODUCT_INPUT", "Scenario rpcSteps must be a non-empty array");
  }
  let sends = 0;
  const steps = value.map((step, index) => {
    if (!isPlainObject(step)) {
      fail("ERR_PRODUCT_INPUT", `Scenario rpcSteps[${index}] must be an object`);
    }
    const keys = Object.keys(step);
    if (keys.length === 1 && keys[0] === "control") {
      if (!allowControls || typeof step.control !== "function") {
        fail("ERR_PRODUCT_INPUT", `Scenario rpcSteps[${index}].control is unavailable`);
      }
      return Object.freeze({ control: step.control });
    }
    if (keys.some((key) => key !== "send" && key !== "waitFor") || !Object.hasOwn(step, "waitFor")) {
      fail("ERR_PRODUCT_INPUT", `Scenario rpcSteps[${index}] must use send and waitFor fields`);
    }
    const waitFor = copyJson(step.waitFor, `Scenario rpcSteps[${index}].waitFor`);
    if (!isPlainObject(waitFor) || Object.keys(waitFor).length === 0) {
      fail("ERR_PRODUCT_INPUT", `Scenario rpcSteps[${index}].waitFor must be a non-empty object`);
    }
    if (Object.values(waitFor).some((entry) => entry !== null && typeof entry === "object")) {
      fail("ERR_PRODUCT_INPUT", `Scenario rpcSteps[${index}].waitFor values must be scalar`);
    }
    const send = step.send === undefined
      ? undefined
      : copyJson(step.send, `Scenario rpcSteps[${index}].send`);
    if (send !== undefined && !isPlainObject(send)) {
      fail("ERR_PRODUCT_INPUT", `Scenario rpcSteps[${index}].send must be an object`);
    }
    if (send !== undefined) sends += 1;
    return Object.freeze({ ...(send === undefined ? {} : { send }), waitFor });
  });
  if (sends === 0) fail("ERR_PRODUCT_INPUT", "Scenario rpcSteps must send at least one command");
  return Object.freeze(steps);
}

function copyLimit(value, label, defaultValue) {
  const selected = value ?? defaultValue;
  if (!Number.isSafeInteger(selected) || selected < 0) {
    fail("ERR_PRODUCT_INPUT", `${label} must be a non-negative safe integer`);
  }
  return selected;
}

function copySignal(value, label = "Scenario signal") {
  if (value === undefined) return undefined;
  if (!(value instanceof AbortSignal)) {
    fail("ERR_PRODUCT_INPUT", `${label} must be an AbortSignal`);
  }
  return value;
}

function scenarioSnapshot(scenario, sandboxEnvironment) {
  if (!isPlainObject(scenario)) fail("ERR_PRODUCT_INPUT", "Product scenario must be an object");
  const cell = copyCell(scenario.cell);
  if (!PRODUCT_MODES.has(scenario.mode)) fail("ERR_PRODUCT_MODE", "Product scenario mode is unsupported");
  const stdin = copyInput(scenario.stdin);
  const rpcSteps = copyRpcSteps(scenario.rpcSteps);
  if (stdin !== undefined && rpcSteps !== undefined) {
    fail("ERR_PRODUCT_INPUT", "Scenario stdin and rpcSteps are mutually exclusive");
  }
  if (rpcSteps !== undefined && scenario.mode !== "rpc") {
    fail("ERR_PRODUCT_INPUT", "Scenario rpcSteps require RPC mode");
  }
  return Object.freeze({
    cell,
    mode: scenario.mode,
    arguments: Object.freeze(copyArguments(scenario.arguments)),
    environment: Object.freeze(copyEnvironment(scenario.environment, sandboxEnvironment)),
    stdin,
    rpcSteps,
    timeoutMs: copyLimit(scenario.timeoutMs, "Scenario timeoutMs", 30_000),
    maxOutputBytes: copyLimit(scenario.maxOutputBytes, "Scenario maxOutputBytes", 1024 * 1024),
    signal: copySignal(scenario.signal),
    prepare: scenario.prepare,
  });
}

function mergePrepared(snapshot, prepared, sandboxEnvironment) {
  const base = {
    ...snapshot,
    arguments: Object.freeze(copyArguments(snapshot.arguments)),
    environment: Object.freeze(copyEnvironment(snapshot.environment, sandboxEnvironment)),
    stdin: copyInput(snapshot.stdin),
    rpcSteps: copyRpcSteps(snapshot.rpcSteps, { allowControls: true }),
    signal: copySignal(snapshot.signal),
    prepare: undefined,
  };
  if (prepared === undefined) return Object.freeze(base);
  if (!isPlainObject(prepared)) fail("ERR_PRODUCT_INPUT", "Scenario prepare() must return an object");
  const allowed = new Set([
    "arguments",
    "environment",
    "stdin",
    "rpcSteps",
    "timeoutMs",
    "maxOutputBytes",
    "signal",
    "productExecutions",
  ]);
  const extra = Object.keys(prepared).find((key) => !allowed.has(key));
  if (extra !== undefined) fail("ERR_PRODUCT_INPUT", "Scenario prepare() returned an unsupported field");
  const stdin = prepared.stdin === undefined ? base.stdin : copyInput(prepared.stdin);
  const rpcSteps = prepared.rpcSteps === undefined
    ? base.rpcSteps
    : copyRpcSteps(prepared.rpcSteps, { allowControls: true });
  if (stdin !== undefined && rpcSteps !== undefined) {
    fail("ERR_PRODUCT_INPUT", "Prepared stdin and rpcSteps are mutually exclusive");
  }
  if (rpcSteps !== undefined && base.mode !== "rpc") {
    fail("ERR_PRODUCT_INPUT", "Prepared rpcSteps require RPC mode");
  }
  const merged = {
    ...base,
    arguments: prepared.arguments === undefined
      ? base.arguments
      : Object.freeze([...base.arguments, ...copyArguments(prepared.arguments)]),
    environment: prepared.environment === undefined
      ? base.environment
      : Object.freeze(Object.assign(
          Object.create(null),
          base.environment,
          copyEnvironment(prepared.environment, sandboxEnvironment),
        )),
    stdin,
    rpcSteps,
    timeoutMs: prepared.timeoutMs === undefined
      ? base.timeoutMs
      : copyLimit(prepared.timeoutMs, "Prepared timeoutMs", base.timeoutMs),
    maxOutputBytes: prepared.maxOutputBytes === undefined
      ? base.maxOutputBytes
      : copyLimit(prepared.maxOutputBytes, "Prepared maxOutputBytes", base.maxOutputBytes),
    signal: prepared.signal === undefined
      ? base.signal
      : copySignal(prepared.signal, "Prepared signal"),
  };
  return Object.freeze({
    ...merged,
    productExecutions: prepared.productExecutions === undefined
      ? undefined
      : copyProductExecutions(prepared.productExecutions, merged, sandboxEnvironment),
  });
}

function copyProductExecution(value, base, sandboxEnvironment, index) {
  if (!isPlainObject(value)) {
    fail("ERR_PRODUCT_INPUT", `Prepared productExecutions[${index}] must be an object`);
  }
  const allowed = new Set([
    "arguments",
    "environment",
    "stdin",
    "rpcSteps",
    "timeoutMs",
    "maxOutputBytes",
    "signal",
  ]);
  const extra = Object.keys(value).find((key) => !allowed.has(key));
  if (extra !== undefined) {
    fail("ERR_PRODUCT_INPUT", `Prepared productExecutions[${index}] returned an unsupported field`);
  }
  const stdin = Object.hasOwn(value, "stdin") ? copyInput(value.stdin) : base.stdin;
  const rpcSteps = Object.hasOwn(value, "rpcSteps")
    ? copyRpcSteps(value.rpcSteps, { allowControls: true })
    : base.rpcSteps;
  if (stdin !== undefined && rpcSteps !== undefined) {
    fail("ERR_PRODUCT_INPUT", `Prepared productExecutions[${index}] cannot combine stdin and rpcSteps`);
  }
  if (rpcSteps !== undefined && base.mode !== "rpc") {
    fail("ERR_PRODUCT_INPUT", `Prepared productExecutions[${index}] RPC steps require RPC mode`);
  }
  return Object.freeze({
    ...base,
    arguments: Object.hasOwn(value, "arguments")
      ? Object.freeze(copyArguments(value.arguments))
      : base.arguments,
    environment: Object.hasOwn(value, "environment")
      ? Object.freeze(Object.assign(
          Object.create(null),
          base.environment,
          copyEnvironment(value.environment, sandboxEnvironment),
        ))
      : base.environment,
    stdin,
    rpcSteps,
    timeoutMs: Object.hasOwn(value, "timeoutMs")
      ? copyLimit(value.timeoutMs, `Prepared productExecutions[${index}].timeoutMs`, base.timeoutMs)
      : base.timeoutMs,
    maxOutputBytes: Object.hasOwn(value, "maxOutputBytes")
      ? copyLimit(
          value.maxOutputBytes,
          `Prepared productExecutions[${index}].maxOutputBytes`,
          base.maxOutputBytes,
        )
      : base.maxOutputBytes,
    signal: Object.hasOwn(value, "signal")
      ? copySignal(value.signal, `Prepared productExecutions[${index}].signal`)
      : base.signal,
    productExecutions: undefined,
  });
}

function copyProductExecutions(value, base, sandboxEnvironment) {
  if (!Array.isArray(value) || value.length !== 2) {
    fail("ERR_PRODUCT_INPUT", "Prepared productExecutions must contain exactly two segments");
  }
  return Object.freeze(value.map((execution, index) =>
    copyProductExecution(execution, base, sandboxEnvironment, index)));
}

function opaqueScenarioSnapshot(snapshot) {
  const handle = Object.freeze({});
  scenarioSnapshots.set(handle, snapshot);
  return handle;
}

function snapshotDetails(handle) {
  const snapshot = scenarioSnapshots.get(handle);
  if (snapshot === undefined) {
    fail("ERR_PRODUCT_INPUT", "Product scenario snapshot was not constructed by this harness");
  }
  return snapshot;
}

export function createProductScenarioSnapshot(scenario, sandboxEnvironment = Object.create(null)) {
  if (!isPlainObject(sandboxEnvironment)) {
    fail("ERR_PRODUCT_INPUT", "Scenario sandbox environment must be an object");
  }
  return opaqueScenarioSnapshot(scenarioSnapshot(scenario, sandboxEnvironment));
}

function validateSandboxAndRegistry(sandbox, registry) {
  if (!isPlainObject(sandbox) || typeof sandbox.cwd !== "string" || !isAbsolute(sandbox.cwd)) {
    fail("ERR_PRODUCT_INPUT", "Scenario sandbox must provide an absolute cwd");
  }
  if (!isPlainObject(sandbox.env)) fail("ERR_PRODUCT_INPUT", "Scenario sandbox must provide an environment object");
  if (!(registry instanceof ProcessRegistry)) {
    fail("ERR_PRODUCT_INPUT", "Product execution requires the supplied ProcessRegistry");
  }
}

export async function prepareProductScenarioSnapshot(handle, sandbox, registry, prepareContext = {}) {
  validateSandboxAndRegistry(sandbox, registry);
  if (!isPlainObject(prepareContext)) {
    fail("ERR_PRODUCT_INPUT", "Scenario prepare context must be an object");
  }
  const snapshot = snapshotDetails(handle);
  if (snapshot.prepare !== undefined && typeof snapshot.prepare !== "function") {
    fail("ERR_PRODUCT_INPUT", "Scenario prepare must be a function");
  }
  const prepared = snapshot.prepare === undefined
    ? undefined
    : await snapshot.prepare(Object.freeze({
        ...prepareContext,
        sandbox,
        registry,
        cell: snapshot.cell,
      }));
  return opaqueScenarioSnapshot(mergePrepared(snapshot, prepared, sandbox.env));
}

function boundedBytes(limit) {
  const chunks = [];
  let bytes = 0;
  return {
    append(value) {
      if (bytes >= limit) return;
      const chunk = Buffer.isBuffer(value) ? value : Buffer.from(value);
      const kept = chunk.subarray(0, limit - bytes);
      if (kept.length > 0) {
        chunks.push(Buffer.from(kept));
        bytes += kept.length;
      }
    },
    finish() {
      return Buffer.concat(chunks, bytes);
    },
  };
}

function decodeUtf8(buffer) {
  const decoder = new StringDecoder("utf8");
  return decoder.write(buffer) + decoder.end();
}

function resultFromBounded(details, snapshot, bounded, status, spawn) {
  const descriptor = PRODUCT_MODE_DESCRIPTORS[snapshot.mode];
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
    rpcStepCount: snapshot.rpcSteps?.length ?? 0,
    outcome,
    stdout: bounded.stdout,
    stderr: bounded.stderr,
    stdoutBytes: bounded.stdoutBytes,
    stderrBytes: bounded.stderrBytes,
    stdoutTruncated: bounded.stdoutTruncated,
    stderrTruncated: bounded.stderrTruncated,
    timing: { ...bounded.timing },
    ...(spawn === undefined ? {} : { spawn }),
  };
  return deepFreeze(result);
}

function matchesRecord(record, expected) {
  return isPlainObject(record) && Object.entries(expected).every(
    ([key, value]) => Object.is(record[key], value),
  );
}

function createRpcSequenceDriver(steps, maxBufferedBytes) {
  const decoder = new StringDecoder("utf8");
  const records = [];
  let buffered = "";
  let queuedBytes = 0;
  let driverError;
  let waiter;

  const rejectDriver = (error) => {
    driverError ??= error;
    buffered = "";
    records.length = 0;
    queuedBytes = 0;
    if (waiter !== undefined) {
      const current = waiter;
      waiter = undefined;
      current.reject(driverError);
    }
  };
  const enforceBound = () => {
    if (queuedBytes + Buffer.byteLength(buffered) > maxBufferedBytes) {
      rejectDriver(new Error(`RPC sequence buffered output exceeded ${maxBufferedBytes} bytes`));
      return false;
    }
    return true;
  };
  const publish = (record, bytes) => {
    if (waiter !== undefined && matchesRecord(record, waiter.expected)) {
      const current = waiter;
      waiter = undefined;
      current.resolve(record);
      return;
    }
    records.push({ record, bytes });
    queuedBytes += bytes;
    enforceBound();
  };
  const parseLines = (text) => {
    if (driverError !== undefined) return;
    buffered += text;
    while (true) {
      const newline = buffered.indexOf("\n");
      if (newline < 0) {
        enforceBound();
        return;
      }
      const line = buffered.slice(0, newline).replace(/\r$/u, "");
      const bytes = Buffer.byteLength(buffered.slice(0, newline + 1));
      buffered = buffered.slice(newline + 1);
      if (line.length === 0) continue;
      try {
        publish(JSON.parse(line), bytes);
      } catch (error) {
        rejectDriver(error);
        return;
      }
      if (driverError !== undefined) return;
    }
  };
  const waitFor = (expected) => {
    if (driverError !== undefined) return Promise.reject(driverError);
    const existingIndex = records.findIndex(({ record }) => matchesRecord(record, expected));
    if (existingIndex >= 0) {
      const [existing] = records.splice(existingIndex, 1);
      queuedBytes -= existing.bytes;
      return Promise.resolve(existing.record);
    }
    if (waiter !== undefined) throw new Error("RPC sequence cannot wait for two records concurrently");
    const deferred = Promise.withResolvers();
    waiter = { expected, ...deferred };
    return deferred.promise;
  };
  const writeCommand = (child, command) => new Promise((resolve, reject) => {
    child.stdin.write(`${JSON.stringify(command)}\n`, (error) => {
      if (error) reject(error);
      else resolve();
    });
  });

  return {
    onStdout(chunk) {
      parseLines(decoder.write(chunk));
    },
    finish() {
      parseLines(decoder.end());
      if (driverError !== undefined) throw driverError;
      if (buffered.length > 0) {
        throw new Error("RPC sequence ended with a partial JSON record");
      }
    },
    async drive(child) {
      const closed = new Promise((_, reject) => {
        child.once("close", () => reject(new Error("Product closed before the RPC sequence completed")));
      });
      for (const step of steps) {
        if (step.control !== undefined) {
          await step.control(child);
          continue;
        }
        const observed = waitFor(step.waitFor);
        if (step.send !== undefined) await writeCommand(child, step.send);
        await Promise.race([observed, closed]);
      }
    },
  };
}

export function getProductResultEvidence(result) {
  const evidence = productResultEvidence.get(result);
  if (evidence === undefined) fail("ERR_PRODUCT_INPUT", "Product result was not constructed by this harness");
  const copied = {
    stdout: Buffer.from(evidence.stdout),
    stderr: Buffer.from(evidence.stderr),
  };
  if (evidence.executions !== undefined) {
    copied.executions = Object.freeze(evidence.executions.map((execution) => Object.freeze({
      stdout: Buffer.from(execution.stdout),
      stderr: Buffer.from(execution.stderr),
    })));
  }
  return Object.freeze(copied);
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
async function runProductExecution(details, snapshot, sandbox, registry) {
  const descriptor = PRODUCT_MODE_DESCRIPTORS[snapshot.mode];
  const childEnvironment = Object.assign(Object.create(null), sandbox.env);
  delete childEnvironment.PI_RS_NATIVE_BINDING;
  delete childEnvironment.NODE_OPTIONS;
  delete childEnvironment.NODE_PATH;
  Object.assign(childEnvironment, snapshot.environment);
  if (details.binding !== undefined) childEnvironment.PI_RS_NATIVE_BINDING = details.binding.path;

  const command = details.launch === "direct" ? details.artifact.path : details.nodeRuntime.path;
  const processArguments = details.launch === "direct"
    ? [...descriptor.flags, ...snapshot.arguments]
    : [details.script.path, ...descriptor.flags, ...snapshot.arguments];
  let bounded;
  let outcome = "exited";
  let spawn;
  const stdout = boundedBytes(snapshot.maxOutputBytes);
  const stderr = boundedBytes(snapshot.maxOutputBytes);
  const rpcSequence = snapshot.rpcSteps === undefined
    ? undefined
    : createRpcSequenceDriver(snapshot.rpcSteps, snapshot.maxOutputBytes);
  try {
    // Portable pathname launch retains one inherent interval from this final identity check to spawn.
    const fresh = await reverifyDriver(details);
    assertConstructionDriverIdentity(details, fresh);
    bounded = await runBounded({
      command,
      args: processArguments,
      cwd: sandbox.cwd,
      env: childEnvironment,
      input: snapshot.stdin,
      drive: rpcSequence?.drive,
      timeoutMs: snapshot.timeoutMs,
      maxOutputBytes: snapshot.maxOutputBytes,
      signal: snapshot.signal,
      registry,
      onStdout: (chunk) => {
        stdout.append(chunk);
        rpcSequence?.onStdout(chunk);
      },
      onStderr: (chunk) => stderr.append(chunk),
    });
    rpcSequence?.finish();
  } catch (error) {
    if (error instanceof ProcessTimeoutError) {
      bounded = error.result;
      outcome = "timeout";
    } else if (error instanceof ProcessCancelledError) {
      bounded = error.result;
      outcome = "cancelled";
    } else if (error instanceof ProcessSpawnError) {
      bounded = error.result;
      outcome = "spawn-error";
      spawn = Object.freeze({ cleanupErrorCount: error.cleanupErrors.length });
    } else {
      throw error;
    }
  }
  const result = resultFromBounded(details, snapshot, bounded, outcome, spawn);
  productResultEvidence.set(result, Object.freeze({
    stdout: stdout.finish(),
    stderr: stderr.finish(),
  }));
  assertNoSecretOutput(snapshot, result);
  return result;
}

function successfulProductExecution(result) {
  return result.outcome.status === "exited" &&
    result.outcome.exitCode === 0 &&
    result.outcome.signal === null &&
    result.stdoutTruncated === false &&
    result.stderrTruncated === false;
}

function productSequenceResult(details, snapshot, executions, stdout, stderr) {
  const descriptor = PRODUCT_MODE_DESCRIPTORS[snapshot.mode];
  const first = executions[0];
  const last = executions.at(-1);
  const boundedStdout = stdout.subarray(0, snapshot.maxOutputBytes);
  const boundedStderr = stderr.subarray(0, snapshot.maxOutputBytes);
  return deepFreeze({
    schemaVersion: 1,
    kind: "product-sequence-result",
    endpoint: details.endpoint,
    mode: snapshot.mode,
    protocol: descriptor.protocol,
    presentation: descriptor.presentation,
    executionCount: executions.length,
    plannedExecutionCount: snapshot.productExecutions.length,
    executions: [...executions],
    outcome: { ...last.outcome },
    stdout: decodeUtf8(boundedStdout),
    stderr: decodeUtf8(boundedStderr),
    stdoutBytes: executions.reduce((total, execution) => total + execution.stdoutBytes, 0),
    stderrBytes: executions.reduce((total, execution) => total + execution.stderrBytes, 0),
    stdoutTruncated: stdout.length > snapshot.maxOutputBytes ||
      executions.some(({ stdoutTruncated }) => stdoutTruncated),
    stderrTruncated: stderr.length > snapshot.maxOutputBytes ||
      executions.some(({ stderrTruncated }) => stderrTruncated),
    timing: {
      startedAtMs: first.timing.startedAtMs,
      spawnedAtMs: first.timing.spawnedAtMs,
      endedAtMs: last.timing.endedAtMs,
      durationMs: last.timing.endedAtMs - first.timing.startedAtMs,
    },
  });
}

export async function runPreparedProductScenario(driver, handle, sandbox, registry) {
  const details = driverDetails.get(driver);
  if (details === undefined) fail("ERR_PRODUCT_INPUT", "Product driver was not constructed by this harness");
  validateSandboxAndRegistry(sandbox, registry);
  const snapshot = mergePrepared(snapshotDetails(handle), undefined, sandbox.env);
  if (snapshot.cell.endpoint !== details.endpoint) {
    fail("ERR_PRODUCT_ENDPOINT", "Scenario cell endpoint does not match the concrete product driver");
  }
  if (snapshot.cell.platform !== HOST_PLATFORM) {
    fail("ERR_PRODUCT_PLATFORM", "Scenario cell platform does not match the current host");
  }
  if (snapshot.mode === "tui") {
    fail("ERR_PRODUCT_TRANSPORT", "TUI mode requires a reviewed PTY or ConPTY transport");
  }
  if (snapshot.productExecutions === undefined) {
    return runProductExecution(details, snapshot, sandbox, registry);
  }

  const executions = [];
  const executionEvidence = [];
  for (const execution of snapshot.productExecutions) {
    const result = await runProductExecution(details, execution, sandbox, registry);
    executions.push(result);
    executionEvidence.push(productResultEvidence.get(result));
    if (!successfulProductExecution(result)) break;
  }
  const stdout = Buffer.concat(executionEvidence.map((evidence) => evidence.stdout));
  const stderr = Buffer.concat(executionEvidence.map((evidence) => evidence.stderr));
  const result = productSequenceResult(details, snapshot, executions, stdout, stderr);
  productResultEvidence.set(result, Object.freeze({
    stdout: Buffer.from(stdout.subarray(0, snapshot.maxOutputBytes)),
    stderr: Buffer.from(stderr.subarray(0, snapshot.maxOutputBytes)),
    executions: Object.freeze(executionEvidence.map((evidence) => Object.freeze({
      stdout: Buffer.from(evidence.stdout),
      stderr: Buffer.from(evidence.stderr),
    }))),
  }));
  return result;
}


/**
 * Execute one real product endpoint through its verified concrete driver.
 */
export async function runProductScenario(driver, scenario, sandbox, registry) {
  const snapshot = createProductScenarioSnapshot(scenario, sandbox?.env);
  const prepared = await prepareProductScenarioSnapshot(snapshot, sandbox, registry);
  return runPreparedProductScenario(driver, prepared, sandbox, registry);
}
