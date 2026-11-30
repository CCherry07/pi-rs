import { randomBytes } from "node:crypto";
import { readdir } from "node:fs/promises";
import { createConnection, createServer } from "node:net";
import { resolve } from "node:path";

const PROTOCOL_VERSION = 1;
const MAX_CONTROL_BYTES = 64 * 1024;
const CONTROL_ENVIRONMENT_KEY = "PI_CONFORMANCE_LIFECYCLE_CONTROL";
const GENERATION_ENVIRONMENT_KEY = "PI_CONFORMANCE_LIFECYCLE_GENERATION";
const RESOURCE_STATES = Object.freeze(["registered", "closing", "closed"]);

export const LIFECYCLE_BARRIER_NAMES = Object.freeze([
  "candidatePrepared",
  "candidateActivated",
  "beforePublish",
  "descendantAcquiring",
  "mutationSubmitted",
  "cleanupStarted",
]);

export const LIFECYCLE_RESOURCE_KINDS = Object.freeze([
  "childPids",
  "listeners",
  "lockFiles",
  "sessionRegistrations",
  "callbackIds",
  "partialFiles",
]);

const RESOURCE_KINDS = new Set(LIFECYCLE_RESOURCE_KINDS);
const RESOURCE_STATE_SET = new Set(RESOURCE_STATES);

export class LifecycleControlError extends Error {
  constructor(code, message, options) {
    super(message, options);
    this.name = "LifecycleControlError";
    this.code = code;
  }
}

function deferred() {
  const result = Promise.withResolvers();
  result.promise.catch(() => {});
  return result;
}

function lifecycleError(code, message, options) {
  return new LifecycleControlError(code, message, options);
}

function writeRecord(socket, record) {
  return new Promise((resolvePromise, reject) => {
    socket.write(`${JSON.stringify(record)}\n`, (error) => {
      if (error) reject(error);
      else resolvePromise();
    });
  });
}

function normalizeDescriptor(value) {
  let descriptor = value;
  if (typeof descriptor === "string") {
    try {
      descriptor = JSON.parse(Buffer.from(descriptor, "base64url").toString("utf8"));
    } catch (error) {
      throw lifecycleError(
        "ERR_LIFECYCLE_DESCRIPTOR",
        "Lifecycle control descriptor is not valid base64url JSON",
        { cause: error },
      );
    }
  }
  if (
    !descriptor ||
    typeof descriptor !== "object" ||
    descriptor.protocolVersion !== PROTOCOL_VERSION ||
    descriptor.host !== "127.0.0.1" ||
    !Number.isSafeInteger(descriptor.port) ||
    descriptor.port < 1 ||
    descriptor.port > 65_535 ||
    typeof descriptor.token !== "string" ||
    descriptor.token.length < 16
  ) {
    throw lifecycleError("ERR_LIFECYCLE_DESCRIPTOR", "Lifecycle control descriptor is invalid");
  }
  return descriptor;
}

function validateClientId(clientId) {
  if (typeof clientId !== "string" || clientId.length === 0 || clientId.length > 256) {
    throw lifecycleError("ERR_LIFECYCLE_CLIENT", "Lifecycle control clientId is invalid");
  }
}

function validateGenerationId(generationId) {
  if (typeof generationId !== "string" || generationId.length === 0 || generationId.length > 256) {
    throw lifecycleError("ERR_LIFECYCLE_GENERATION", "Lifecycle control generationId is invalid");
  }
}

function validateResource(kind, id) {
  if (!RESOURCE_KINDS.has(kind)) {
    throw lifecycleError("ERR_LIFECYCLE_RESOURCE", `Unknown lifecycle resource kind: ${kind}`);
  }
  if (
    (kind === "childPids" && (!Number.isSafeInteger(id) || id < 1)) ||
    (kind !== "childPids" && (typeof id !== "string" || id.length === 0))
  ) {
    throw lifecycleError("ERR_LIFECYCLE_RESOURCE", `Invalid lifecycle resource identifier for ${kind}`);
  }
}

function resourceKey(id) {
  return `${typeof id}:${String(id)}`;
}

function emptyResourceInventory() {
  return Object.fromEntries(LIFECYCLE_RESOURCE_KINDS.map((kind) => [kind, []]));
}

function compareResourceIds(left, right) {
  if (typeof left === "number" && typeof right === "number") return left - right;
  return String(left).localeCompare(String(right));
}

function freezeSnapshot(resources) {
  const snapshot = Object.fromEntries(RESOURCE_STATES.map((state) => {
    const byKind = emptyResourceInventory();
    for (const kind of LIFECYCLE_RESOURCE_KINDS) {
      byKind[kind] = [...resources[kind].values()]
        .filter((entry) => entry.state === state)
        .map((entry) => entry.id)
        .sort(compareResourceIds);
      Object.freeze(byKind[kind]);
    }
    return [state, Object.freeze(byKind)];
  }));
  return Object.freeze(snapshot);
}

export function projectLifecycleCleanup(snapshots) {
  const entries = Object.entries(snapshots ?? {});
  const observedKinds = LIFECYCLE_RESOURCE_KINDS.filter((kind) => entries.some(([, snapshot]) =>
    ["registered", "closing", "closed"].some((state) =>
      (snapshot?.[state]?.[kind] ?? []).length > 0)));
  const remaining = Object.fromEntries(observedKinds.map((kind) => [
    kind,
    entries.flatMap(([generationId, snapshot]) => ["registered", "closing"].flatMap((state) =>
      (snapshot?.[state]?.[kind] ?? []).map((value) => ({ generationId, state, value })))),
  ]));
  return {
    complete: observedKinds.length > 0 && Object.values(remaining).every((values) => values.length === 0),
    observedKinds,
    remaining,
  };
}

function isLockFile(name) {
  return name.endsWith(".lock");
}

function isPartialFile(name) {
  return (
    name.endsWith(".partial") ||
    name.includes(".partial.") ||
    name.startsWith(".partial-") ||
    name.endsWith(".tmp")
  );
}

async function walkInventoryRoot(root, found) {
  let entries;
  try {
    entries = await readdir(root, { withFileTypes: true });
  } catch (error) {
    if (error?.code === "ENOENT") return;
    throw error;
  }

  for (const entry of entries) {
    const path = resolve(root, entry.name);
    if (entry.isDirectory()) {
      await walkInventoryRoot(path, found);
    } else if (entry.isFile()) {
      if (isLockFile(entry.name)) found.lockFiles.add(path);
      if (isPartialFile(entry.name)) found.partialFiles.add(path);
    }
  }
}

function listenLoopback(server) {
  return new Promise((resolvePromise, reject) => {
    const onError = (error) => {
      server.off("listening", onListening);
      reject(error);
    };
    const onListening = () => {
      server.off("error", onError);
      resolvePromise(server.address());
    };
    server.once("error", onError);
    server.once("listening", onListening);
    server.listen(0, "127.0.0.1");
  });
}

function closeServer(server, sockets) {
  for (const socket of sockets) socket.destroy();
  sockets.clear();
  if (!server.listening) return Promise.resolve();
  return new Promise((resolvePromise, reject) => {
    server.close((error) => {
      if (error) reject(error);
      else resolvePromise();
    });
  });
}

function parseControlLines(state, chunk, onRecord, onFailure) {
  state.buffer += chunk;
  if (Buffer.byteLength(state.buffer) > MAX_CONTROL_BYTES) {
    onFailure(lifecycleError("ERR_LIFECYCLE_PROTOCOL", "Lifecycle control message exceeded its byte limit"));
    return;
  }
  while (true) {
    const newline = state.buffer.indexOf("\n");
    if (newline < 0) return;
    const line = state.buffer.slice(0, newline).replace(/\r$/u, "");
    state.buffer = state.buffer.slice(newline + 1);
    if (line.length === 0) continue;
    let record;
    try {
      record = JSON.parse(line);
    } catch (error) {
      onFailure(lifecycleError("ERR_LIFECYCLE_PROTOCOL", "Lifecycle control message was not JSON", { cause: error }));
      return;
    }
    onRecord(record);
  }
}

export async function createLifecycleControl({ registry, roots = [] } = {}) {
  if (!registry || typeof registry.registerCloseable !== "function") {
    throw new TypeError("Lifecycle control requires a ProcessRegistry-compatible registry");
  }
  if (!Array.isArray(roots) || roots.some((root) => {
    try {
      validateGenerationId(root?.generationId);
    } catch {
      return true;
    }
    return typeof root?.path !== "string" || root.path.length === 0;
  })) {
    throw new TypeError("Lifecycle inventory roots must have generation IDs and non-empty paths");
  }

  const canonicalRoots = new Map();
  for (const root of roots) {
    const paths = canonicalRoots.get(root.generationId) ?? [];
    paths.push(resolve(root.path));
    canonicalRoots.set(root.generationId, paths);
  }
  const token = randomBytes(24).toString("base64url");
  const sockets = new Set();
  const generations = new Map();
  const ownerGenerations = new Map();
  let closePromise;

  const lifecycleGeneration = (generationId) => {
    validateGenerationId(generationId);
    let generation = generations.get(generationId);
    if (generation === undefined) {
      generation = {
        generationId,
        cleanupStarted: false,
        barriers: new Map(LIFECYCLE_BARRIER_NAMES.map((name) => [name, {
          name,
          phase: "pending",
          arrival: deferred(),
        }])),
        mutationResult: deferred(),
        mutationResultReported: false,
        resources: Object.fromEntries(
          LIFECYCLE_RESOURCE_KINDS.map((kind) => [kind, new Map()]),
        ),
        view: undefined,
      };
      generations.set(generationId, generation);
    }
    return generation;
  };
  for (const generationId of canonicalRoots.keys()) lifecycleGeneration(generationId);

  const transitionResource = (generationId, state, kind, id) => {
    if (!RESOURCE_STATE_SET.has(state)) {
      throw lifecycleError("ERR_LIFECYCLE_RESOURCE", `Unknown lifecycle resource state: ${state}`);
    }
    validateResource(kind, id);
    const generation = lifecycleGeneration(generationId);
    const key = resourceKey(id);
    const current = generation.resources[kind].get(key);
    if (state === "registered") {
      if (current !== undefined) {
        throw lifecycleError(
          "ERR_LIFECYCLE_DUPLICATE_TRANSITION",
          `${kind} resource ${String(id)} was already registered for generation ${generationId}`,
        );
      }
      generation.resources[kind].set(key, { id, state });
      return;
    }
    if (current === undefined) {
      throw lifecycleError(
        "ERR_LIFECYCLE_RESOURCE_TRANSITION",
        `${kind} resource ${String(id)} was not registered for generation ${generationId}`,
      );
    }
    if (current.state === "closed" || current.state === state) {
      throw lifecycleError(
        "ERR_LIFECYCLE_DUPLICATE_TRANSITION",
        `${kind} resource ${String(id)} already entered ${current.state}`,
      );
    }
    if (state === "closing" && current.state !== "registered") {
      throw lifecycleError(
        "ERR_LIFECYCLE_RESOURCE_TRANSITION",
        `${kind} resource ${String(id)} cannot return to closing`,
      );
    }
    current.state = state;
  };

  const observePreparedGeneration = (fixtureGenerationId, manifest) => {
    const generation = lifecycleGeneration(fixtureGenerationId);
    if (!manifest || typeof manifest !== "object" || typeof manifest.generationId !== "string") {
      throw lifecycleError("ERR_LIFECYCLE_OWNER_OBSERVATION", "Extension host generation manifest is invalid");
    }
    if (!Array.isArray(manifest.agentPlugins) ||
      !Array.isArray(manifest.providerPlugins) ||
      !Array.isArray(manifest.sessionPlugins)) {
      throw lifecycleError("ERR_LIFECYCLE_OWNER_OBSERVATION", "Extension host generation plugins are invalid");
    }
    if (ownerGenerations.has(manifest.generationId)) {
      throw lifecycleError(
        "ERR_LIFECYCLE_DUPLICATE_TRANSITION",
        `Extension host generation ${manifest.generationId} was already observed`,
      );
    }

    const sessionRegistrationIds = manifest.sessionPlugins.map((plugin) => plugin.id);
    const callbackIds = [
      ...manifest.agentPlugins.flatMap((plugin) => [
        ...plugin.tools.flatMap((tool) => [tool.callbackId, tool.prepareCallbackId].filter(Boolean)),
        ...plugin.commands.map((command) => command.callbackId),
        ...plugin.hooks.map((hook) => hook.callbackId),
      ]),
      ...manifest.providerPlugins.flatMap((plugin) => plugin.hooks.map((hook) => hook.callbackId)),
      ...manifest.sessionPlugins.flatMap((plugin) => plugin.hooks.map((hook) => hook.callbackId)),
    ];
    const observedResources = [
      ...sessionRegistrationIds.map((id) => ["sessionRegistrations", id]),
      ...callbackIds.map((id) => ["callbackIds", id]),
    ];
    const observedKeys = new Set();
    for (const [kind, id] of observedResources) {
      validateResource(kind, id);
      const key = `${kind}:${resourceKey(id)}`;
      if (observedKeys.has(key) || generation.resources[kind].has(resourceKey(id))) {
        throw lifecycleError(
          "ERR_LIFECYCLE_DUPLICATE_TRANSITION",
          `${kind} resource ${String(id)} was already registered for generation ${fixtureGenerationId}`,
        );
      }
      observedKeys.add(key);
    }

    ownerGenerations.set(manifest.generationId, {
      fixtureGenerationId,
      phase: "registered",
      sessionRegistrationIds,
      callbackIds,
    });
    for (const [kind, id] of observedResources) {
      transitionResource(fixtureGenerationId, "registered", kind, id);
    }
  };

  const closeOwnerGeneration = (fixtureGenerationId, ownerGenerationId) => {
    const ownerGeneration = ownerGenerations.get(ownerGenerationId);
    if (ownerGeneration === undefined || ownerGeneration.phase === "closed") return;
    if (ownerGeneration.fixtureGenerationId !== fixtureGenerationId) {
      throw lifecycleError(
        "ERR_LIFECYCLE_OWNER_OBSERVATION",
        `Extension host generation ${ownerGenerationId} belongs to fixture generation ${ownerGeneration.fixtureGenerationId}`,
      );
    }
    ownerGeneration.phase = "closed";
    for (const id of ownerGeneration.sessionRegistrationIds) {
      closeResource(fixtureGenerationId, "sessionRegistrations", id);
    }
    for (const id of ownerGeneration.callbackIds) {
      closeResource(fixtureGenerationId, "callbackIds", id);
    }
  };

  const closeResource = (generationId, kind, id) => {
    const current = lifecycleGeneration(generationId).resources[kind].get(resourceKey(id));
    if (current === undefined || current.state === "closed") return;
    current.state = "closed";
  };

  const beginGenerationCleanup = (generationId) => {
    const generation = lifecycleGeneration(generationId);
    generation.cleanupStarted = true;
    for (const kind of LIFECYCLE_RESOURCE_KINDS) {
      for (const resource of generation.resources[kind].values()) {
        if (resource.state === "registered") resource.state = "closing";
      }
    }
  };

  const cancelPendingGeneration = (generationId, error) => {
    const generation = lifecycleGeneration(generationId);
    for (const barrier of generation.barriers.values()) {
      if (barrier.phase === "pending") barrier.arrival.reject(error);
    }
    if (!generation.mutationResultReported) generation.mutationResult.reject(error);
  };

  const cancelPendingGenerations = (error) => {
    for (const generationId of generations.keys()) cancelPendingGeneration(generationId, error);
  };

  const server = createServer((socket) => {
    sockets.add(socket);
    socket.setEncoding("utf8");
    socket.setNoDelay(true);
    const state = {
      authenticated: false,
      buffer: "",
      clientId: undefined,
      generationId: undefined,
    };
    const sendResponse = (record) => {
      void writeRecord(socket, record).catch(() => socket.destroy());
    };
    const failSocket = (error) => {
      void writeRecord(socket, {
        type: "error",
        code: error?.code ?? "ERR_LIFECYCLE_PROTOCOL",
        message: error instanceof Error ? error.message : String(error),
      }).catch(() => {}).finally(() => socket.destroy());
    };
    const respondError = (requestId, error) => sendResponse({
      type: "error",
      requestId,
      code: error?.code ?? "ERR_LIFECYCLE_PROTOCOL",
      message: error instanceof Error ? error.message : String(error),
    });
    const handleRecord = (record) => {
      if (!record || typeof record !== "object" || typeof record.type !== "string") {
        failSocket(lifecycleError("ERR_LIFECYCLE_PROTOCOL", "Lifecycle control record is invalid"));
        return;
      }
      if (!state.authenticated) {
        if (record.type !== "hello" || record.token !== token) {
          failSocket(lifecycleError("ERR_LIFECYCLE_AUTH", "Lifecycle control authentication failed"));
          return;
        }
        try {
          validateClientId(record.clientId);
          validateGenerationId(record.generationId);
        } catch (error) {
          failSocket(error);
          return;
        }
        state.authenticated = true;
        state.clientId = record.clientId;
        state.generationId = record.generationId;
        lifecycleGeneration(state.generationId);
        sendResponse({
          type: "ack",
          requestId: record.requestId,
          generationId: state.generationId,
        });
        return;
      }
      if (!Number.isSafeInteger(record.requestId) || record.requestId < 1) {
        failSocket(lifecycleError("ERR_LIFECYCLE_PROTOCOL", "Lifecycle control requestId is invalid"));
        return;
      }
      if (record.generationId !== state.generationId) {
        respondError(
          record.requestId,
          lifecycleError(
            "ERR_LIFECYCLE_GENERATION",
            `Lifecycle control record generation ${String(record.generationId)} does not match ${state.generationId}`,
          ),
        );
        return;
      }
      if (record.type === "barrier") {
        const generation = lifecycleGeneration(state.generationId);
        const barrier = generation.barriers.get(record.name);
        if (barrier === undefined) {
          respondError(
            record.requestId,
            lifecycleError("ERR_LIFECYCLE_UNKNOWN_BARRIER", `Unknown lifecycle barrier: ${String(record.name)}`),
          );
          return;
        }
        if (barrier.phase !== "pending") {
          respondError(
            record.requestId,
            lifecycleError(
              "ERR_LIFECYCLE_DUPLICATE_TRANSITION",
              `Lifecycle barrier ${barrier.name} already entered ${barrier.phase}`,
            ),
          );
          return;
        }
        barrier.phase = "arrived";
        barrier.socket = socket;
        barrier.requestId = record.requestId;
        barrier.clientId = state.clientId;
        if (barrier.name === "cleanupStarted") beginGenerationCleanup(state.generationId);
        barrier.arrival.resolve(Object.freeze({
          clientId: state.clientId,
          generationId: state.generationId,
          name: barrier.name,
        }));
        return;
      }
      if (record.type === "mutationResult") {
        try {
          const generation = lifecycleGeneration(state.generationId);
          if (generation.mutationResultReported) {
            throw lifecycleError(
              "ERR_LIFECYCLE_DUPLICATE_TRANSITION",
              `Lifecycle mutation result was already reported for generation ${state.generationId}`,
            );
          }
          if (record.outcome !== "accepted" && record.outcome !== "rejected") {
            throw lifecycleError("ERR_LIFECYCLE_PROTOCOL", "Lifecycle mutation outcome is invalid");
          }
          if (record.outcome === "rejected" && (typeof record.message !== "string" || record.message.length === 0)) {
            throw lifecycleError("ERR_LIFECYCLE_PROTOCOL", "Rejected lifecycle mutation requires a message");
          }
          if (record.outcome === "accepted" && typeof record.mcpRegistered !== "boolean") {
            throw lifecycleError(
              "ERR_LIFECYCLE_PROTOCOL",
              "Accepted lifecycle mutation requires MCP registration evidence",
            );
          }
          const result = record.outcome === "accepted"
            ? Object.freeze({ outcome: "accepted", mcpRegistered: record.mcpRegistered })
            : Object.freeze({ outcome: "rejected", message: record.message });
          generation.mutationResultReported = true;
          generation.mutationResult.resolve(result);
          sendResponse({
            type: "ack",
            requestId: record.requestId,
            generationId: state.generationId,
          });
        } catch (error) {
          respondError(record.requestId, error);
        }
        return;
      }
      respondError(
        record.requestId,
        lifecycleError("ERR_LIFECYCLE_PROTOCOL", `Unknown lifecycle control record: ${record.type}`),
      );
    };
    socket.on("data", (chunk) => parseControlLines(state, chunk, handleRecord, failSocket));
    socket.once("close", () => sockets.delete(socket));
    socket.once("error", () => {});
  });

  const address = await listenLoopback(server);
  const descriptor = Object.freeze({
    protocolVersion: PROTOCOL_VERSION,
    host: "127.0.0.1",
    port: address.port,
    token,
  });
  const encodedDescriptor = Buffer.from(JSON.stringify(descriptor)).toString("base64url");

  const close = () => {
    if (!closePromise) {
      cancelPendingGenerations(lifecycleError(
        "ERR_LIFECYCLE_CONTROL_CLOSED",
        "Lifecycle control closed",
      ));
      closePromise = closeServer(server, sockets);
    }
    return closePromise;
  };
  registry.registerCloseable(close);

  const scanFiles = async (generationId) => {
    const generation = lifecycleGeneration(generationId);
    const found = { lockFiles: new Set(), partialFiles: new Set() };
    for (const root of canonicalRoots.get(generationId) ?? []) {
      await walkInventoryRoot(root, found);
    }
    for (const kind of ["lockFiles", "partialFiles"]) {
      for (const id of found[kind]) {
        if (!generation.resources[kind].has(resourceKey(id))) {
          transitionResource(
            generationId,
            generation.cleanupStarted ? "closing" : "registered",
            kind,
            id,
          );
        }
      }
      for (const entry of generation.resources[kind].values()) {
        if (entry.state !== "closed" && !found[kind].has(entry.id)) entry.state = "closed";
      }
    }
  };

  const generationView = (generationId) => {
    const generation = lifecycleGeneration(generationId);
    if (generation.view !== undefined) return generation.view;
    const view = {
      generationId,
      mutationResult: generation.mutationResult.promise,
      wait(name) {
        const barrier = generation.barriers.get(name);
        if (barrier === undefined) {
          return Promise.reject(lifecycleError(
            "ERR_LIFECYCLE_UNKNOWN_BARRIER",
            `Unknown lifecycle barrier: ${name}`,
          ));
        }
        return barrier.arrival.promise;
      },
      async release(name) {
        const barrier = generation.barriers.get(name);
        if (barrier === undefined) {
          throw lifecycleError("ERR_LIFECYCLE_UNKNOWN_BARRIER", `Unknown lifecycle barrier: ${name}`);
        }
        if (barrier.phase === "released") {
          throw lifecycleError(
            "ERR_LIFECYCLE_DUPLICATE_TRANSITION",
            `Lifecycle barrier ${name} was already released for generation ${generationId}`,
          );
        }
        if (barrier.phase !== "arrived") {
          throw lifecycleError(
            "ERR_LIFECYCLE_RELEASE_STATE",
            `Lifecycle barrier ${name} has not arrived for generation ${generationId}`,
          );
        }
        barrier.phase = "released";
        await writeRecord(barrier.socket, {
          type: "released",
          requestId: barrier.requestId,
          generationId,
          name,
        });
      },
    };
    for (const name of LIFECYCLE_BARRIER_NAMES) {
      Object.defineProperty(view, name, {
        enumerable: true,
        value: generation.barriers.get(name).arrival.promise,
      });
    }
    generation.view = Object.freeze(view);
    return generation.view;
  };

  const control = {
    descriptor,
    environment(generationId) {
      validateGenerationId(generationId);
      return Object.freeze({
        [CONTROL_ENVIRONMENT_KEY]: encodedDescriptor,
        [GENERATION_ENVIRONMENT_KEY]: generationId,
      });
    },
    generation(generationId) {
      return generationView(generationId);
    },
    trackProcess(generationId, child) {
      if (!child || typeof child.once !== "function" || !Number.isSafeInteger(child.pid)) {
        throw new TypeError("Tracked lifecycle process must be a spawned child process");
      }
      transitionResource(generationId, "registered", "childPids", child.pid);
      const onClose = () => {
        closeResource(generationId, "childPids", child.pid);
        cancelPendingGeneration(generationId, lifecycleError(
          "ERR_LIFECYCLE_PROCESS_EXIT",
          `Tracked lifecycle process ${child.pid} exited before all barriers arrived for generation ${generationId}`,
        ));
      };
      if (child.exitCode !== null || child.signalCode !== null) queueMicrotask(onClose);
      else child.once("close", onClose);
      return child;
    },
    trackListener(generationId, listener, id) {
      if (!listener || typeof listener.once !== "function") {
        throw new TypeError("Tracked lifecycle listener must emit close");
      }
      validateResource("listeners", id);
      transitionResource(generationId, "registered", "listeners", id);
      listener.once("close", () => closeResource(generationId, "listeners", id));
      return listener;
    },
    trackExtensionHost(host) {
      if (!host || typeof host.dispatch !== "function") {
        throw new TypeError("Tracked lifecycle extension host must expose dispatch");
      }
      return Object.freeze({
        generation(fixtureGenerationId) {
          lifecycleGeneration(fixtureGenerationId);
          return Object.freeze({
            async dispatch(rawOperation, nativeContext) {
              const operation = JSON.parse(rawOperation);
              const result = await host.dispatch(rawOperation, nativeContext);
              if (operation.type === "prepareGeneration") {
                observePreparedGeneration(fixtureGenerationId, JSON.parse(result));
              } else if (operation.type === "retireGeneration") {
                closeOwnerGeneration(fixtureGenerationId, operation.generationId);
              }
              return result;
            },
          });
        },
      });
    },
    async snapshot(generationId) {
      await scanFiles(generationId);
      return freezeSnapshot(lifecycleGeneration(generationId).resources);
    },
    async assertResourceState(generationId, state, kind, id) {
      if (!RESOURCE_STATE_SET.has(state)) {
        throw lifecycleError("ERR_LIFECYCLE_RESOURCE", `Unknown lifecycle resource state: ${state}`);
      }
      validateResource(kind, id);
      await scanFiles(generationId);
      const resource = lifecycleGeneration(generationId).resources[kind].get(resourceKey(id));
      if (resource?.state !== state) {
        throw lifecycleError(
          "ERR_LIFECYCLE_RESOURCE_STATE",
          `${kind} resource ${String(id)} is ${resource?.state ?? "unobserved"} for generation ${generationId}, expected ${state}`,
        );
      }
    },
    close,
  };
  return Object.freeze(control);
}

export async function connectLifecycleControl(
  descriptorInput,
  { clientId = `client-${process.pid}`, generationId } = {},
) {
  const descriptor = normalizeDescriptor(descriptorInput);
  validateClientId(clientId);
  validateGenerationId(generationId);
  const socket = createConnection({ host: descriptor.host, port: descriptor.port });
  socket.setEncoding("utf8");
  socket.setNoDelay(true);
  const connected = deferred();
  const requests = new Map();
  const parser = { buffer: "" };
  let nextRequestId = 1;
  let closePromise;

  const rejectRequests = (error) => {
    connected.reject(error);
    for (const request of requests.values()) request.reject(error);
    requests.clear();
  };
  const handleRecord = (record) => {
    if (!record || typeof record !== "object") {
      rejectRequests(lifecycleError("ERR_LIFECYCLE_PROTOCOL", "Lifecycle control response is invalid"));
      socket.destroy();
      return;
    }
    const request = requests.get(record.requestId);
    if (request === undefined) return;
    if (record.type === "error") {
      requests.delete(record.requestId);
      request.reject(lifecycleError(record.code ?? "ERR_LIFECYCLE_PROTOCOL", record.message ?? "Lifecycle control failed"));
      return;
    }
    if (record.type === request.responseType) {
      requests.delete(record.requestId);
      request.resolve(record);
    }
  };
  socket.on("data", (chunk) => parseControlLines(parser, chunk, handleRecord, (error) => {
    rejectRequests(error);
    socket.destroy();
  }));
  socket.once("error", (error) => rejectRequests(lifecycleError(
    "ERR_LIFECYCLE_CONTROL_CLOSED",
    "Lifecycle control connection failed",
    { cause: error },
  )));
  socket.once("close", () => rejectRequests(lifecycleError(
    "ERR_LIFECYCLE_CONTROL_CLOSED",
    "Lifecycle control connection closed",
  )));

  const request = async (record, responseType) => {
    const requestId = nextRequestId;
    nextRequestId += 1;
    const response = deferred();
    requests.set(requestId, { ...response, responseType });
    try {
      await writeRecord(socket, { ...record, generationId, requestId });
    } catch (error) {
      requests.delete(requestId);
      response.reject(error);
    }
    return response.promise;
  };

  socket.once("connect", () => {
    request({ type: "hello", token: descriptor.token, clientId }, "ack").then(
      connected.resolve,
      connected.reject,
    );
  });
  await connected.promise;

  return Object.freeze({
    clientId,
    generationId,
    barrier(name) {
      return request({ type: "barrier", name }, "released").then(() => undefined);
    },
    mutationResult(result) {
      return request({ type: "mutationResult", ...result }, "ack").then(() => undefined);
    },
    close() {
      if (!closePromise) {
        closePromise = new Promise((resolvePromise) => {
          if (socket.destroyed) {
            resolvePromise();
            return;
          }
          socket.once("close", resolvePromise);
          socket.end();
        });
      }
      return closePromise;
    },
  });
}
