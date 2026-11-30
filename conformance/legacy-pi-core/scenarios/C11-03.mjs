import { writeFile } from "node:fs/promises";
import { join, resolve } from "node:path";
import { pathToFileURL } from "node:url";

const normalizers = Object.freeze([
  "temp-paths",
  "generated-uuids",
  "timestamps",
  "loopback-ports",
]);
const inventoryKinds = Object.freeze([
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

function emptyObservedInventory(inventory) {
  return inventoryKinds.every((kind) => (inventory[kind] ?? []).length === 0);
}

function remainingInventory(final) {
  return Object.fromEntries(inventoryKinds.map((kind) => [kind, Object.entries(final ?? {}).flatMap(
    ([generationId, snapshot]) => ["registered", "closing"].flatMap((state) =>
      (snapshot?.[state]?.[kind] ?? []).map((value) => ({ generationId, state, value })),
    ),
  )]));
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
          if (rebuildsOnMutation) {
            await provider.candidatePrepared;
            evidence.sequence.push("provider-candidate-prepared");
          }
          await startup.mutationSubmitted;
          evidence.sequence.push("mutation-submitted");
          await startup.release("mutationSubmitted");
          evidence.mutation = await startup.mutationResult;
          evidence.sequence.push("mutation-settled");
          if (!rebuildsOnMutation) return;

          await provider.release("candidatePrepared");
          await startup.cleanupStarted;
          await startup.release("cleanupStarted");
          evidence.sequence.push("provider-published", "startup-retired");

          await mcp.candidatePrepared;
          evidence.sequence.push("mcp-candidate-prepared");
          await mcp.release("candidatePrepared");
          await provider.cleanupStarted;
          await provider.release("cleanupStarted");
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
    environment: usesExtension ? control.environment(startupGenerationId) : {},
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
  const cleanupSnapshots = Object.values(evidence?.final ?? {});
  const cleanupComplete = cleanupSnapshots.length > 0 && cleanupSnapshots.every((snapshot) =>
    emptyObservedInventory(snapshot.registered) && emptyObservedInventory(snapshot.closing));
  const remaining = remainingInventory(evidence?.final);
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
      provider: providerRegistered ? "applied" : "absent",
      mcp: mcpRegistered ? "applied" : "absent",
      transactional: accepted && providerRegistered && mcpRegistered && replacementSettled && mutation?.success === true,
      sequence: ["mutation-submitted", "mutation-settled", "provider-applied", "mcp-applied"],
    },
    cleanup: {
      complete: cleanupComplete,
      observedKinds: [
        ...inventoryKinds,
      ],
      remaining,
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
