import { watch } from "node:fs";
import { readFile, writeFile } from "node:fs/promises";
import { basename, dirname, join, resolve } from "node:path";
import { pathToFileURL } from "node:url";

const normalizers = Object.freeze([
  "temp-paths",
  "generated-uuids",
  "timestamps",
  "loopback-ports",
]);
const lifecycleResourceKinds = Object.freeze([
  "childPids",
  "listeners",
  "lockFiles",
  "sessionRegistrations",
  "callbackIds",
  "partialFiles",
]);
const runtimeEvidence = new Map();
const regressionReferences = Object.freeze({
  "dynamic-mutation-interleaving":
    "domains/coding/src/dynamic_mcp.rs#dropping_prepared_candidate_preserves_only_later_mutations",
  "complete-resource-cleanup":
    "domains/coding/tests/integration/mcp_lifecycle.rs#reload_reuses_transport_but_new_same_path_resume_and_fork_replace_it",
});

async function readTransportMarker(path) {
  try {
    const marker = JSON.parse(await readFile(path, "utf8"));
    return Number.isSafeInteger(marker?.pid) && marker.pid > 0 ? { pid: marker.pid } : undefined;
  } catch (error) {
    if (error?.code === "ENOENT" || error instanceof SyntaxError) return undefined;
    throw error;
  }
}

async function waitForTransportMarker(path, timeoutMs = 5_000) {
  const existing = await readTransportMarker(path);
  if (existing !== undefined) return existing;
  return new Promise((resolvePromise, rejectPromise) => {
    const watcher = watch(dirname(path));
    const timeout = setTimeout(() => {
      watcher.close();
      rejectPromise(new Error("Enabled lifecycle MCP transport did not start"));
    }, timeoutMs);
    const settle = async (name) => {
      if (name !== null && name !== basename(path)) return;
      const marker = await readTransportMarker(path);
      if (marker === undefined) return;
      clearTimeout(timeout);
      watcher.close();
      resolvePromise(marker);
    };
    watcher.on("change", (_event, name) => void settle(name).catch(rejectPromise));
    watcher.once("error", (error) => {
      clearTimeout(timeout);
      watcher.close();
      rejectPromise(error);
    });
    void settle(basename(path)).catch(rejectPromise);
  });
}

function processIsAlive(pid) {
  if (!Number.isSafeInteger(pid) || pid < 1) return false;
  try {
    process.kill(pid, 0);
    return true;
  } catch (error) {
    if (error?.code === "ESRCH") return false;
    if (error?.code === "EPERM") return true;
    throw error;
  }
}

export function projectMutationEvidence({
  outcome,
  providerApplied,
  mcpApplied,
  responseSucceeded,
  events,
}) {
  const providerSubmitted = events.indexOf("provider-mutation-submitted");
  const providerPrepared = events.indexOf("provider-candidate-prepared");
  const mcpSubmitted = events.indexOf("mcp-mutation-submitted");
  const providerActivated = events.indexOf("provider-candidate-activated");
  const providerBeforePublish = events.indexOf("provider-before-publish");
  const providerPublished = events.indexOf("provider-published");
  const mcpPrepared = events.indexOf("mcp-candidate-prepared");
  const mcpActivated = events.indexOf("mcp-candidate-activated");
  const mcpBeforePublish = events.indexOf("mcp-before-publish");
  const mcpPublished = events.indexOf("mcp-published");
  const overlappedOnePreparation = providerSubmitted >= 0 &&
    providerPrepared > providerSubmitted &&
    mcpSubmitted > providerPrepared &&
    providerActivated > mcpSubmitted &&
    providerBeforePublish > providerActivated &&
    providerPublished > providerBeforePublish;
  const publishedBoth = mcpPrepared > providerPublished &&
    mcpActivated > mcpPrepared &&
    mcpBeforePublish > mcpActivated &&
    mcpPublished > mcpBeforePublish;
  return {
    outcome,
    provider: providerApplied ? "applied" : "absent",
    mcp: mcpApplied ? "applied" : "absent",
    transactional: outcome === "accepted" &&
      providerApplied === true &&
      mcpApplied === true &&
      responseSucceeded === true &&
      overlappedOnePreparation &&
      publishedBoth,
    sequence: [...events],
  };
}

function projectLifecycleCleanup(snapshots) {
  const entries = Object.entries(snapshots ?? {});
  const observedKinds = lifecycleResourceKinds.filter((kind) => entries.some(([, snapshot]) =>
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

function key(cell) {
  return `${cell.variantId}\0${cell.endpoint}\0${cell.platform}`;
}

function platformName() {
  return process.platform === "darwin" ? "macos" : process.platform === "win32" ? "windows" : "linux";
}

function commandId(variant, operation) {
  return `c11-03:${variant}:${operation}`;
}

function responseStep(command, success = true) {
  return {
    send: command,
    waitFor: {
      type: "response",
      id: command.id,
      command: command.type,
      success,
    },
  };
}

function outputRecords(result) {
  return result.stdout
    .trim()
    .split(/\r?\n/u)
    .filter(Boolean)
    .map((line) => JSON.parse(line));
}

function response(records, variant, operation) {
  return records.find(
    (record) => record.type === "response" && record.id === commandId(variant, operation),
  );
}

function findVariant(records) {
  const record = records.find(
    (candidate) => typeof candidate?.id === "string" && candidate.id.startsWith("c11-03:"),
  );
  return record?.id.split(":", 3)[1] ?? null;
}

async function lifecycleExtension(sandbox, generationIds) {
  const source = resolve(process.cwd(), "conformance/legacy-pi-core/fixtures/lifecycle-extension.ts");
  const path = join(sandbox.cwd, "c11-mutation-extension.ts");
  const counter = join(sandbox.cwd, "c11-mutation-extension.count");
  await writeFile(path, `
import { existsSync, readFileSync, writeFileSync } from "node:fs";
import lifecycleExtension from ${JSON.stringify(pathToFileURL(source).href)};
import { connectLifecycleControl } from ${JSON.stringify(pathToFileURL(
    resolve(process.cwd(), "conformance/legacy-pi-core/fixtures/lifecycle-control.mjs"),
  ).href)};

const generationIds = ${JSON.stringify(generationIds)};

export default async function c11MutationExtension(pi) {
  const count = existsSync(${JSON.stringify(counter)})
    ? Number.parseInt(readFileSync(${JSON.stringify(counter)}, "utf8"), 10)
    : 0;
  const generationId = generationIds[count];
  writeFileSync(${JSON.stringify(counter)}, String(count + 1));
  if (!generationId) return;
  if (count > 0) {
    const control = await connectLifecycleControl(
      process.env.PI_CONFORMANCE_LIFECYCLE_CONTROL,
      { clientId: process.pid + ":" + generationId, generationId },
    );
    pi.on("session_shutdown", async () => {
      await control.barrier("cleanupStarted");
      await control.close();
    });
    pi.on("session_start", async () => {
      await control.barrier("candidateActivated");
      await control.barrier("beforePublish");
    });
    pi.registerCommand("lifecycle-inspect", {
      description: "Record settled provider and MCP mutation state",
      handler(_arguments, context) {
        pi.setSessionName(JSON.stringify({
          providerApplied: context.modelRegistry.find("lifecycle-provider", "lifecycle-model") !== undefined,
          mcpApplied: pi.getMcpServers().some(({ name }) => name === "lifecycle-fixture"),
        }));
      },
    });
    await control.barrier("candidatePrepared");
    return;
  }
  const previous = process.env.PI_CONFORMANCE_LIFECYCLE_GENERATION;
  process.env.PI_CONFORMANCE_LIFECYCLE_GENERATION = generationId;
  try {
    await lifecycleExtension(pi);
  } finally {
    if (previous === undefined) delete process.env.PI_CONFORMANCE_LIFECYCLE_GENERATION;
    else process.env.PI_CONFORMANCE_LIFECYCLE_GENERATION = previous;
  }
}
`);
  return path;
}

export async function prepareMutation({ sandbox, registry, cell, fixtures }) {
  const lifecycle = fixtures?.["lifecycle-control"];
  if (typeof lifecycle?.createLifecycleControl !== "function") {
    throw new Error("C11-03 requires the lifecycle control fixture");
  }
  const generationId = `c11-03-${cell.variantId}-${cell.endpoint}`;
  const transportMarker = join(sandbox.cwd, "c11-lifecycle-mcp-transport.json");
  const startupGenerationId = `${generationId}:startup`;
  const providerGenerationId = `${generationId}:provider`;
  const mcpGenerationId = `${generationId}:mcp`;
  const usesExtension = cell.endpoint !== "rust-standalone";
  const rebuildsOnMutation = cell.endpoint === "rust-node";
  const extensionGenerationIds = rebuildsOnMutation
    ? [startupGenerationId, providerGenerationId, mcpGenerationId]
    : [startupGenerationId];
  const roots = usesExtension
    ? extensionGenerationIds.map((id) => ({ generationId: id, path: sandbox.cwd }))
    : [{ generationId, path: sandbox.cwd }];
  const control = await lifecycle.createLifecycleControl({ registry, roots });
  const startup = usesExtension ? control.generation(startupGenerationId) : undefined;
  const provider = rebuildsOnMutation ? control.generation(providerGenerationId) : undefined;
  const mcp = rebuildsOnMutation ? control.generation(mcpGenerationId) : undefined;
  const evidence = {
    control,
    generationId,
    startupGenerationId,
    providerGenerationId,
    mcpGenerationId,
    usesExtension,
    rebuildsOnMutation,
    extensionGenerationIds,
    mutation: undefined,
    sequence: [],
    mutationEvents: [],
    transport: undefined,
    final: undefined,
  };
  runtimeEvidence.set(key(cell), evidence);
  const arguments_ = ["--session-dir", sandbox.sessionDir];
  if (cell.endpoint === "legacy-node") arguments_.push("--agent-dir", sandbox.agentDir);
  if (usesExtension) {
    arguments_.push(
      "--extension",
      await lifecycleExtension(sandbox, extensionGenerationIds),
    );
  }

  const steps = [{
    async control(child) {
      control.trackProcess(usesExtension ? startupGenerationId : generationId, child);
      if (!usesExtension) return;
      await startup.candidatePrepared;
      evidence.sequence.push("startup-prepared");
      await startup.release("candidatePrepared");
      await startup.candidateActivated;
      await startup.release("candidateActivated");
      await startup.beforePublish;
      await startup.release("beforePublish");
      evidence.sequence.push("startup-published");
    },
  }, responseStep({
    type: "get_state",
    id: commandId(cell.variantId, "probe"),
  })];

  if (usesExtension) {
    const mutation = {
      type: "prompt",
      id: commandId(cell.variantId, "mutation"),
      message: "/lifecycle-mutation",
    };
    steps.push(
      {
        control(child) {
          child.stdin.write(`${JSON.stringify(mutation)}\n`);
        },
      },
      {
        async control() {
          await startup.mutationSubmitted;
          evidence.mutationEvents.push("provider-mutation-submitted");
          if (rebuildsOnMutation) {
            await provider.candidatePrepared;
            evidence.mutationEvents.push("provider-candidate-prepared");
            evidence.sequence.push("provider-candidate-prepared");
          }
          evidence.sequence.push("mutation-submitted");
          await startup.release("mutationSubmitted");
          evidence.mutation = await startup.mutationResult;
          if (evidence.mutation.outcome === "accepted") {
            evidence.mutationEvents.push("mcp-mutation-submitted");
            if (!rebuildsOnMutation) {
              evidence.transport = await waitForTransportMarker(transportMarker);
              evidence.sequence.push("transport-started");
            }
          }
          evidence.sequence.push("mutation-settled");
          if (!rebuildsOnMutation) return;

          await provider.release("candidatePrepared");
          await startup.cleanupStarted;
          await startup.release("cleanupStarted");
          await provider.candidateActivated;
          evidence.mutationEvents.push("provider-candidate-activated");
          await provider.release("candidateActivated");
          await provider.beforePublish;
          evidence.mutationEvents.push("provider-before-publish");
          await provider.release("beforePublish");
          evidence.mutationEvents.push("provider-published");
          evidence.sequence.push("provider-published", "startup-retired");

          await mcp.candidatePrepared;
          evidence.mutationEvents.push("mcp-candidate-prepared");
          evidence.sequence.push("mcp-candidate-prepared");
          await mcp.release("candidatePrepared");
          if (evidence.mutation.outcome === "accepted") {
            evidence.transport = await waitForTransportMarker(transportMarker);
            evidence.sequence.push("transport-started");
          }
          await provider.cleanupStarted;
          await provider.release("cleanupStarted");
          await mcp.candidateActivated;
          evidence.mutationEvents.push("mcp-candidate-activated");
          await mcp.release("candidateActivated");
          await mcp.beforePublish;
          evidence.mutationEvents.push("mcp-before-publish");
          await mcp.release("beforePublish");
          evidence.mutationEvents.push("mcp-published");
          evidence.sequence.push("mcp-published", "provider-retired");
        },
      },
      { waitFor: { type: "response", id: mutation.id, command: "prompt", success: true } },
      responseStep({
        type: "get_available_models",
        id: commandId(cell.variantId, "models"),
      }),
      responseStep({
        type: "prompt",
        id: commandId(cell.variantId, "inspect"),
        message: "/lifecycle-inspect",
      }),
      responseStep({
        type: "get_state",
        id: commandId(cell.variantId, "settled"),
      }),
    );
  } else {
    steps.push(responseStep({
      type: "get_state",
      id: commandId(cell.variantId, "standalone"),
    }));
  }

  steps.push({
    async control(child) {
      evidence.sequence.push("cleanup-started");
      child.stdin.end();
      if (!usesExtension) return;
      const active = rebuildsOnMutation ? mcp : startup;
      await active.cleanupStarted;
      evidence.closing = await control.snapshot(
        rebuildsOnMutation ? mcpGenerationId : startupGenerationId,
      );
      await active.release("cleanupStarted");
    },
  });
  return {
    arguments: arguments_,
    environment: usesExtension ? {
      ...control.environment(startupGenerationId),
      PI_CONFORMANCE_MCP_MARKER: transportMarker,
    } : {},
    rpcSteps: steps,
  };
}

export async function projectMutation(result) {
  const records = outputRecords(result);
  const variant = findVariant(records);
  const evidence = variant === null
    ? undefined
    : runtimeEvidence.get(`${variant}\0${result.endpoint}\0${platformName()}`);
  if (evidence !== undefined) {
    evidence.sequence.push("closed");
    const generationIds = evidence.usesExtension
      ? evidence.extensionGenerationIds
      : [evidence.generationId];
    evidence.final = Object.fromEntries(await Promise.all(generationIds.map(async (generationId) => [
      generationId,
      await evidence.control.snapshot(generationId),
    ])));
  }
  const terminal = result.outcome?.status === "exited" && result.outcome?.exitCode === 0;
  const probe = variant === null ? undefined : response(records, variant, "probe");
  const standalone = variant === null ? undefined : response(records, variant, "standalone");
  const mutation = variant === null ? undefined : response(records, variant, "mutation");
  const models = variant === null ? undefined : response(records, variant, "models");
  const settled = variant === null ? undefined : response(records, variant, "settled");
  const cleanup = projectLifecycleCleanup(evidence?.final ?? {});
  const cleanupComplete = cleanup.complete;
  const accepted = evidence?.mutation?.outcome === "accepted";
  let inspected = {};
  try {
    inspected = JSON.parse(settled?.data?.sessionName ?? "{}");
  } catch {
    inspected = {};
  }
  const mcpRegistered = evidence?.mutation?.mcpRegistered === true && inspected.mcpApplied === true;
  const providerRegistered = models?.data?.models?.some(
    (model) => model.provider === "lifecycle-provider" && model.id === "lifecycle-model",
  ) === true && inspected.providerApplied === true;
  const replacementSettled = evidence?.rebuildsOnMutation
    ? evidence.sequence.includes("provider-published") && evidence.sequence.includes("mcp-published")
    : true;
  const mutationEvidence = projectMutationEvidence({
    outcome: evidence?.mutation?.outcome ?? null,
    providerApplied: providerRegistered,
    mcpApplied: mcpRegistered,
    responseSucceeded: mutation?.success === true,
    events: evidence?.mutationEvents ?? [],
  });
  const transport = evidence?.transport === undefined
    ? { started: false, closed: false, pid: null }
    : {
        started: true,
        closed: !processIsAlive(evidence.transport.pid),
        pid: evidence.transport.pid,
      };
  const productDivergence = result.endpoint === "rust-standalone";
  const succeeded = productDivergence
    ? terminal && probe?.success === true && standalone?.success === true && cleanupComplete
    : terminal &&
      probe?.success === true &&
      mutation?.success === true &&
      accepted &&
      providerRegistered &&
      mcpRegistered &&
      replacementSettled &&
      transport.started &&
      transport.closed &&
      cleanupComplete;
  return {
    variant,
    succeeded,
    mutation: productDivergence ? {
      outcome: "covered-by-rust-regression",
      regressionReference: variant === null ? null : regressionReferences[variant],
    } : {
      outcome: accepted && providerRegistered && mcpRegistered && replacementSettled
        ? "applied"
        : evidence?.mutation?.outcome ?? null,
      provider: mutationEvidence.provider,
      mcp: mutationEvidence.mcp,
      transactional: mutationEvidence.transactional,
      ...(variant === "dynamic-mutation-interleaving"
        ? { sequence: mutationEvidence.sequence }
        : {}),
    },
    transport,
    cleanup: {
      complete: cleanupComplete,
      observedKinds: cleanup.observedKinds,
      remaining: cleanup.remaining,
    },
  };
}

export const C11_03 = {
  createScenario({ cell }) {
    const regressionReference = regressionReferences[cell.variantId];
    if (regressionReference === undefined) {
      throw new Error(`Unsupported C11-03 variant ${cell.variantId}`);
    }
    return {
      cell,
      mode: "rpc",
      arguments: [],
      environment: {},
      timeoutMs: 30_000,
      maxOutputBytes: 1024 * 1024,
      normalizers: [...normalizers],
      normalizerContext: {},
      comparisonContract: {
        contract: "provider and MCP mutation submitted during preparation settles before complete observed cleanup",
      },
      regressionReference,
      prepareExport: "prepareMutation",
      projectorExport: "projectMutation",
    };
  },
};
