import { spawn as spawnChild } from "node:child_process";
import { performance } from "node:perf_hooks";

const DEFAULT_MAX_OUTPUT_BYTES = 1024 * 1024;
const TERMINATION_GRACE_MS = 250;
const TERMINATION_DEADLINE_MS = 2_000;
const USE_PROCESS_GROUPS = process.platform !== "win32";

export class ProcessSpawnError extends Error {
  constructor(message, { cause, cleanupErrors = [] } = {}) {
    super(message, { cause });
    this.name = "ProcessSpawnError";
    this.code = "ERR_PROCESS_SPAWN";
    this.cleanupErrors = Object.freeze([...cleanupErrors]);
  }
}

export class ProcessTimeoutError extends Error {
  constructor(timeoutMs, result, { cleanupErrors = [] } = {}) {
    super(`Process exceeded its ${timeoutMs} ms deadline`);
    this.name = "ProcessTimeoutError";
    this.code = "ERR_PROCESS_TIMEOUT";
    this.timeoutMs = timeoutMs;
    this.result = result;
    this.cleanupErrors = Object.freeze([...cleanupErrors]);
  }
}

export class ProcessCancelledError extends Error {
  constructor(reason, result, { cause, cleanupErrors = [] } = {}) {
    super("Process execution was cancelled", { cause });
    this.name = "ProcessCancelledError";
    this.code = "ERR_PROCESS_CANCELLED";
    this.reason = reason;
    this.result = result;
    this.cleanupErrors = Object.freeze([...cleanupErrors]);
  }
}

function collectCleanupErrors(error) {
  return error instanceof AggregateError ? [...error.errors] : [error];
}

function validateSpawnSpec(spec) {
  if (!spec || typeof spec !== "object") {
    throw new TypeError("Process spawn specification must be an object");
  }
  if (typeof spec.command !== "string" || spec.command.length === 0) {
    throw new TypeError("Process command must be a non-empty string");
  }
  if (spec.args !== undefined && !Array.isArray(spec.args)) {
    throw new TypeError("Process arguments must be an array");
  }
}

function closedProcess(child) {
  return new Promise((resolve) => {
    child.once("close", (exitCode, signal) => resolve({ exitCode, signal }));
  });
}

function processGroupIsAlive(pid) {
  if (!USE_PROCESS_GROUPS || pid === undefined) return false;
  try {
    process.kill(-pid, 0);
    return true;
  } catch (error) {
    if (error?.code === "ESRCH") return false;
    if (error?.code === "EPERM") return true;
    throw error;
  }
}

function signalUnixProcessTree(child, signal) {
  if (child.pid !== undefined) {
    try {
      process.kill(-child.pid, signal);
      return;
    } catch (error) {
      if (error?.code !== "ESRCH") {
        try {
          child.kill(signal);
          return;
        } catch {
          throw error;
        }
      }
    }
  }
  try {
    child.kill(signal);
  } catch (error) {
    if (error?.code !== "ESRCH") throw error;
  }
}

function waitForDeadline(promise, timeoutMs, message) {
  return new Promise((resolve, reject) => {
    const timeout = setTimeout(() => reject(new Error(message)), timeoutMs);
    promise.then(
      (value) => {
        clearTimeout(timeout);
        resolve(value);
      },
      (error) => {
        clearTimeout(timeout);
        reject(error);
      },
    );
  });
}

async function waitForProcessGroupExit(pid, timeoutMs) {
  const deadline = performance.now() + timeoutMs;
  while (processGroupIsAlive(pid)) {
    if (performance.now() >= deadline) {
      throw new Error("Process group did not exit after forced termination");
    }
    await new Promise((resolve) => setTimeout(resolve, 5));
  }
}

async function runTaskkill(pid) {
  await new Promise((resolve, reject) => {
    const taskkill = spawnChild("taskkill", ["/PID", String(pid), "/T", "/F"], {
      shell: false,
      stdio: "ignore",
      windowsHide: true,
    });
    taskkill.once("error", reject);
    taskkill.once("close", (exitCode) => {
      if (exitCode === 0 || exitCode === 128) resolve();
      else reject(new Error(`taskkill exited with status ${exitCode}`));
    });
  });
}

async function terminateProcessTree(entry) {
  const { child, closed } = entry;
  entry.terminating = true;
  const pid = child.pid;

  if (process.platform === "win32" && pid !== undefined) {
    let taskkillError;
    try {
      await runTaskkill(pid);
    } catch (error) {
      taskkillError = error;
    }
    await waitForDeadline(closed, TERMINATION_DEADLINE_MS, "Process did not close after taskkill");
    if (taskkillError && child.exitCode === null && child.signalCode === null) throw taskkillError;
    return;
  }

  if (pid === undefined) {
    await waitForDeadline(closed, TERMINATION_DEADLINE_MS, "Failed process did not close");
    return;
  }

  signalUnixProcessTree(child, "SIGTERM");
  const forceKill = setTimeout(() => {
    try {
      signalUnixProcessTree(child, "SIGKILL");
    } catch {
      // The bounded close wait below reports a tree that remains alive.
    }
  }, TERMINATION_GRACE_MS);
  try {
    await waitForDeadline(
      closed,
      TERMINATION_GRACE_MS + TERMINATION_DEADLINE_MS,
      "Process did not close after forced termination",
    );
    if (processGroupIsAlive(pid)) {
      await waitForProcessGroupExit(pid, TERMINATION_DEADLINE_MS);
    }
  } finally {
    clearTimeout(forceKill);
  }
}

function createOutputCapture(limit, onChunk) {
  const chunks = [];
  let storedBytes = 0;
  let totalBytes = 0;

  return {
    append(value) {
      const chunk = Buffer.isBuffer(value) ? value : Buffer.from(value);
      totalBytes += chunk.length;
      onChunk?.(chunk);
      if (storedBytes >= limit) return;
      const kept = chunk.subarray(0, limit - storedBytes);
      if (kept.length > 0) {
        chunks.push(kept);
        storedBytes += kept.length;
      }
    },
    finish() {
      return {
        text: Buffer.concat(chunks, storedBytes).toString("utf8"),
        totalBytes,
        truncated: totalBytes > storedBytes,
      };
    },
  };
}

function closeWithCallback(value, close) {
  return new Promise((resolve, reject) => {
    let settled = false;
    const finish = (error) => {
      if (settled) return;
      settled = true;
      if (error) reject(error);
      else resolve();
    };
    try {
      const returned = close.call(value, finish);
      if (returned && typeof returned.then === "function") {
        returned.then(() => finish(), finish);
      }
    } catch (error) {
      finish(error);
    }
  });
}

async function closeValue(value) {
  if (typeof value === "function") {
    await value();
    return;
  }
  if (!value || typeof value !== "object") {
    throw new TypeError("Registered closeable must be a function or an object with close()");
  }
  if (typeof value.close === "function") {
    if (value.close.length > 0) await closeWithCallback(value, value.close);
    else await value.close();
    return;
  }
  if (typeof value[Symbol.asyncDispose] === "function") {
    await value[Symbol.asyncDispose]();
    return;
  }
  throw new TypeError("Registered closeable must provide close()");
}

export class ProcessRegistry {
  #children = new Map();
  #closeables = new Map();
  #closePromise;
  #closing = false;
  #closed = false;

  spawn(spec) {
    validateSpawnSpec(spec);
    if (this.#closing || this.#closed) throw new Error("Process registry is already closing");

    const child = spawnChild(spec.command, spec.args ?? [], {
      cwd: spec.cwd,
      env: spec.env ?? Object.create(null),
      detached: USE_PROCESS_GROUPS,
      shell: false,
      stdio: spec.stdio ?? ["pipe", "pipe", "pipe"],
      windowsHide: true,
    });
    const entry = { child, closed: closedProcess(child), terminating: false };
    this.#children.set(child, entry);
    child.once("close", () => {
      if (entry.terminating) return;
      if (processGroupIsAlive(child.pid)) return;
      this.#children.delete(child);
    });
    return child;
  }

  registerCloseable(value) {
    if (this.#closed) throw new Error("Process registry is already closed");
    if (
      typeof value !== "function" &&
      (!value ||
        typeof value !== "object" ||
        (typeof value.close !== "function" && typeof value[Symbol.asyncDispose] !== "function"))
    ) {
      throw new TypeError("Registered closeable must be a function or an object with close()");
    }
    if (!this.#closeables.has(value)) {
      this.#closeables.set(value, { value, closePromise: undefined });
    }
    return value;
  }

  snapshot() {
    return Object.freeze({
      children: this.#children.size,
      closeables: this.#closeables.size,
    });
  }

  closeAll(_reason) {
    if (!this.#closePromise) {
      this.#closing = true;
      this.#closePromise = this.#drain();
    }
    return this.#closePromise;
  }

  async #drain() {
    const errors = [];
    while (this.#children.size > 0 || this.#closeables.size > 0) {
      const operations = [];
      for (const entry of this.#children.values()) {
        operations.push(
          (async () => {
            try {
              await terminateProcessTree(entry);
            } finally {
              this.#children.delete(entry.child);
            }
          })(),
        );
      }
      for (const entry of this.#closeables.values()) {
        if (!entry.closePromise) {
          entry.closePromise = (async () => {
            try {
              await closeValue(entry.value);
            } finally {
              this.#closeables.delete(entry.value);
            }
          })();
        }
        operations.push(entry.closePromise);
      }
      const results = await Promise.allSettled(operations);
      for (const result of results) {
        if (result.status === "rejected") errors.push(result.reason);
      }
    }
    this.#closing = false;
    this.#closed = true;
    if (errors.length > 0) {
      throw new AggregateError(errors, "One or more registered resources failed to close");
    }
  }
}

export async function runBounded(spec) {
  validateSpawnSpec(spec);
  const maxOutputBytes = spec.maxOutputBytes ?? DEFAULT_MAX_OUTPUT_BYTES;
  if (!Number.isSafeInteger(maxOutputBytes) || maxOutputBytes < 0) {
    throw new TypeError("maxOutputBytes must be a non-negative safe integer");
  }
  if (
    spec.timeoutMs !== undefined &&
    (!Number.isSafeInteger(spec.timeoutMs) || spec.timeoutMs < 0)
  ) {
    throw new TypeError("timeoutMs must be a non-negative safe integer");
  }

  const registry = spec.registry ?? new ProcessRegistry();
  const startedAtMs = performance.now();
  const child = registry.spawn({
    command: spec.command,
    args: spec.args,
    cwd: spec.cwd,
    env: spec.env,
    stdio: ["pipe", "pipe", "pipe"],
  });
  const stdout = createOutputCapture(maxOutputBytes, spec.onStdout);
  const stderr = createOutputCapture(maxOutputBytes, spec.onStderr);
  child.stdout.on("data", (chunk) => stdout.append(chunk));
  child.stderr.on("data", (chunk) => stderr.append(chunk));

  let spawnedAtMs = startedAtMs;
  let didSpawn = false;
  let spawnError;
  child.once("spawn", () => {
    didSpawn = true;
    spawnedAtMs = performance.now();
  });
  child.once("error", (error) => {
    if (!didSpawn) spawnError = error;
  });

  if (spec.input === undefined) child.stdin.end();
  else child.stdin.end(spec.input);

  let completedOutcome;
  const completed = new Promise((resolve) => {
    child.once("close", (code, childSignal) => resolve({ exitCode: code, signal: childSignal }));
  }).then((outcome) => {
    completedOutcome = outcome;
    return outcome;
  });
  let timeout;
  const deadline =
    spec.timeoutMs === undefined
      ? new Promise(() => {})
      : new Promise((resolve) => {
          timeout = setTimeout(() => resolve({ timeout: true }), spec.timeoutMs);
          timeout.unref();
        });
  let abortListener;
  const cancelled =
    spec.signal === undefined
      ? new Promise(() => {})
      : new Promise((resolve) => {
          abortListener = () => resolve({ cancelled: true, reason: spec.signal.reason });
          if (spec.signal.aborted) abortListener();
          else spec.signal.addEventListener("abort", abortListener, { once: true });
        });
  const firstOutcome = await Promise.race([completed, deadline, cancelled]);

  if (timeout) clearTimeout(timeout);
  if (abortListener) spec.signal.removeEventListener("abort", abortListener);

  let cleanupErrors = [];
  if (firstOutcome.timeout || firstOutcome.cancelled) {
    const reason = firstOutcome.timeout
      ? `timeout after ${spec.timeoutMs} ms`
      : firstOutcome.reason;
    try {
      await registry.closeAll(reason);
    } catch (error) {
      cleanupErrors = collectCleanupErrors(error);
    }
  }
  const { exitCode, signal } =
    firstOutcome.timeout || firstOutcome.cancelled
      ? completedOutcome ?? { exitCode: child.exitCode, signal: child.signalCode }
      : firstOutcome;
  if (spawnError) {
    try {
      await registry.closeAll(spawnError);
    } catch (error) {
      cleanupErrors.push(...collectCleanupErrors(error));
    }
    throw new ProcessSpawnError("Process could not be spawned", {
      cause: spawnError,
      cleanupErrors,
    });
  }

  const endedAtMs = performance.now();
  const capturedStdout = stdout.finish();
  const capturedStderr = stderr.finish();
  const result = Object.freeze({
    exitCode,
    signal,
    stdout: capturedStdout.text,
    stderr: capturedStderr.text,
    stdoutBytes: capturedStdout.totalBytes,
    stderrBytes: capturedStderr.totalBytes,
    stdoutTruncated: capturedStdout.truncated,
    stderrTruncated: capturedStderr.truncated,
    timing: Object.freeze({
      startedAtMs,
      spawnedAtMs,
      endedAtMs,
      durationMs: endedAtMs - startedAtMs,
    }),
  });
  if (firstOutcome.timeout) {
    throw new ProcessTimeoutError(spec.timeoutMs, result, { cleanupErrors });
  }
  if (firstOutcome.cancelled) {
    throw new ProcessCancelledError(firstOutcome.reason, result, {
      cause: firstOutcome.reason instanceof Error ? firstOutcome.reason : undefined,
      cleanupErrors,
    });
  }
  return result;
}
