import { join } from "node:path";

const variants = new Set([
  "explicit-request",
  "restorable-session",
  "catalog-default",
  "runtime-fallback",
]);
const runEvidence = new Map();

function evidenceKey(endpoint, variant) {
  return `${endpoint}\0${variant}`;
}

function commandId(variant, operation) {
  return `c05-01:${variant}:${operation}`;
}

function responseStep(command) {
  return {
    send: command,
    waitFor: {
      type: "response",
      id: command.id,
      command: command.type,
      success: true,
    },
  };
}

function eventStep(waitFor) {
  return { waitFor };
}

async function scriptedProvider(fixtures) {
  const supplied = fixtures?.["provider-script"];
  if (
    typeof supplied?.ScriptedTurnServer?.start === "function" &&
    typeof supplied?.completionFrames === "function"
  ) {
    return supplied;
  }
  return import(new URL("../fixtures/provider-script.mjs", import.meta.url));
}

async function catalogFixture(fixtures) {
  const supplied = fixtures?.["model-catalog"];
  if (
    typeof supplied?.writeModelsCatalog === "function" &&
    typeof supplied?.writePrioritySettings === "function" &&
    typeof supplied?.writeModelSelectionSession === "function"
  ) {
    return supplied;
  }
  return import(new URL("../fixtures/model-catalog.mjs", import.meta.url));
}

export async function prepareModelPriority({ sandbox, registry, cell, fixtures }) {
  if (!variants.has(cell.variantId)) {
    throw new Error(`Unsupported C05-01 variant ${cell.variantId}`);
  }
  const providerFixture = await scriptedProvider(fixtures);
  const catalog = await catalogFixture(fixtures);
  const provider = await providerFixture.ScriptedTurnServer.start();
  registry.registerCloseable(provider);

  const modelIds = cell.variantId === "runtime-fallback"
    ? ["fallback-model"]
    : ["explicit-model", "session-model", "catalog-default-model"];

  await catalog.writeModelsCatalog(sandbox.agentDir, {
    fixture: {
      baseUrl: provider.baseUrl,
      api: "openai-completions",
      apiKey: "fixture-key",
      models: modelIds.map((id) => ({
        id,
        name: `Fixture ${id}`,
        contextWindow: 32_000,
        maxTokens: 1_024,
      })),
    },
  });

  if (cell.variantId === "runtime-fallback") {
    await catalog.writePrioritySettings(sandbox.agentDir);
  } else {
    await catalog.writePrioritySettings(sandbox.agentDir, {
      defaultProvider: "fixture",
      defaultModel: "catalog-default-model",
    });
  }

  const arguments_ = [
    "--session-dir",
    sandbox.sessionDir,
    "--no-approve",
  ];
  if (cell.endpoint === "legacy-node") {
    arguments_.push("--agent-dir", sandbox.agentDir);
  }

  const rpcSteps = [];
  if (cell.variantId === "explicit-request" || cell.variantId === "restorable-session") {
    const sessionPath = await catalog.writeModelSelectionSession({
      endpoint: cell.endpoint,
      cwd: sandbox.cwd,
      path: join(sandbox.cwd, `${cell.variantId}.jsonl`),
      provider: "fixture",
      modelId: "session-model",
    });
    arguments_.push("--session", sessionPath);
    if (cell.variantId === "explicit-request") {
      arguments_.push("--provider", "fixture", "--model", "explicit-model");
    }
  }

  rpcSteps.push(
    responseStep({ type: "get_state", id: commandId(cell.variantId, "state") }),
    responseStep({
      type: "prompt",
      id: commandId(cell.variantId, "prompt"),
      message: `Confirm priority ${cell.variantId}.`,
    }),
    {
      control: async () => {
        await provider.awaitRequest(0);
        await provider.release(0, {
          frames: providerFixture.completionFrames([`priority-${cell.variantId}-ok`]),
        });
      },
    },
    eventStep({ type: "agent_settled", aborted: false }),
  );

  runEvidence.set(evidenceKey(cell.endpoint, cell.variantId), { provider });

  return {
    arguments: arguments_,
    rpcSteps,
  };
}

function outputRecords(stdout) {
  return String(stdout ?? "")
    .split(/\r?\n/u)
    .filter(Boolean)
    .map((line) => JSON.parse(line));
}

function findVariant(records) {
  const id = records.find((record) => record.id?.startsWith("c05-01:"))?.id;
  return typeof id === "string" ? id.split(":", 3)[1] : null;
}

function responseById(records, variant, operation) {
  return records.find(
    (record) => record.type === "response" && record.id === commandId(variant, operation),
  );
}

const EXPECTED_BY_VARIANT = Object.freeze({
  "explicit-request": "explicit-model",
  "restorable-session": "session-model",
  "catalog-default": "catalog-default-model",
  "runtime-fallback": "fallback-model",
});

export async function projectModelPriority(result) {
  const records = outputRecords(result.stdout);
  const variant = findVariant(records);
  const stored = variant === null ? undefined : runEvidence.get(evidenceKey(result.endpoint, variant));
  const history = stored?.provider?.history() ?? [];
  const state = variant === null ? undefined : responseById(records, variant, "state")?.data;
  const stateModelId = state?.model?.id ?? null;
  const requestedModelId = history[0]?.body?.model ?? null;
  const expectedModelId = variant === null ? null : EXPECTED_BY_VARIANT[variant] ?? null;
  const healthy = result.outcome?.status === "exited" && result.outcome?.exitCode === 0;

  return {
    variant,
    succeeded: healthy &&
      expectedModelId !== null &&
      history.length === 1 &&
      stateModelId === expectedModelId &&
      requestedModelId === expectedModelId,
    stateModelId,
    requestedModelId,
  };
}

export const C05_01 = {
  createScenario({ cell }) {
    if (!variants.has(cell.variantId)) {
      throw new Error(`Unsupported C05-01 variant ${cell.variantId}`);
    }
    return {
      cell,
      mode: "rpc",
      arguments: [],
      environment: {},
      timeoutMs: 15_000,
      maxOutputBytes: 512 * 1024,
      normalizers: ["generated-uuids", "timestamps", "loopback-ports"],
      normalizerContext: {},
      comparisonContract: {
        contract: "initial model priority: explicit, restorable session, catalog default, runtime fallback",
      },
      regressionReference: "crates/pi-session/src/runtime/selection_intent.rs",
      prepareExport: "prepareModelPriority",
      projectorExport: "projectModelPriority",
    };
  },
};
