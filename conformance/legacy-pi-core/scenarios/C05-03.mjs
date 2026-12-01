import { join } from "node:path";

const variants = new Set([
  "model-selection-persistence",
  "thinking-selection-persistence",
  "tool-selection-persistence",
]);
const runEvidence = new Map();

function evidenceKey(endpoint, variant) {
  return `${endpoint}\0${variant}`;
}

function commandId(variant, operation) {
  return `c05-03:${variant}:${operation}`;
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
    typeof supplied?.writePrioritySettings === "function"
  ) {
    return supplied;
  }
  return import(new URL("../fixtures/model-catalog.mjs", import.meta.url));
}

export async function prepareSelectionPersistence({ sandbox, registry, cell, fixtures }) {
  if (!variants.has(cell.variantId)) {
    throw new Error(`Unsupported C05-03 variant ${cell.variantId}`);
  }
  const providerFixture = await scriptedProvider(fixtures);
  const catalog = await catalogFixture(fixtures);
  const provider = await providerFixture.ScriptedTurnServer.start();
  registry.registerCloseable(provider);

  await catalog.writeModelsCatalog(sandbox.agentDir, {
    fixture: {
      baseUrl: provider.baseUrl,
      api: "openai-completions",
      apiKey: "fixture-key",
      models: [
        {
          id: "fixture-model",
          name: "Fixture Model",
          reasoning: false,
          contextWindow: 32_000,
          maxTokens: 1_024,
        },
        {
          id: "fixture-model-alt",
          name: "Fixture Model Alt",
          reasoning: true,
          contextWindow: 32_000,
          maxTokens: 1_024,
        },
      ],
    },
  });
  await catalog.writePrioritySettings(sandbox.agentDir, {
    defaultProvider: "fixture",
    defaultModel: cell.variantId === "thinking-selection-persistence"
      ? "fixture-model-alt"
      : "fixture-model",
  });

  const sessionPath = join(sandbox.cwd, `${cell.variantId}.jsonl`);
  const baseArgs = [
    "--session",
    sessionPath,
    "--no-approve",
  ];
  if (cell.endpoint === "legacy-node") {
    baseArgs.push("--agent-dir", sandbox.agentDir);
  }

  const firstArgs = [...baseArgs];
  const firstSteps = [];
  if (cell.variantId === "model-selection-persistence") {
    firstSteps.push(
      responseStep({
        type: "set_model",
        id: commandId(cell.variantId, "set-model"),
        provider: "fixture",
        modelId: "fixture-model-alt",
      }),
    );
  } else if (cell.variantId === "thinking-selection-persistence") {
    firstSteps.push(
      responseStep({
        type: "set_thinking_level",
        id: commandId(cell.variantId, "set-thinking"),
        level: "high",
      }),
    );
  } else {
    firstArgs.push("--tools", "read,grep");
  }

  firstSteps.push(
    responseStep({
      type: "prompt",
      id: commandId(cell.variantId, "prompt-first"),
      message: `Persist ${cell.variantId}.`,
    }),
    {
      control: async () => {
        await provider.awaitRequest(0);
        await provider.release(0, {
          frames: providerFixture.completionFrames(["persisted-first"]),
        });
      },
    },
    eventStep({ type: "agent_settled", aborted: false }),
    responseStep({ type: "get_state", id: commandId(cell.variantId, "state-first") }),
  );

  const secondSteps = [
    responseStep({ type: "get_state", id: commandId(cell.variantId, "state-reopen") }),
    responseStep({
      type: "prompt",
      id: commandId(cell.variantId, "prompt-reopen"),
      message: `Restore ${cell.variantId}.`,
    }),
    {
      control: async () => {
        await provider.awaitRequest(1);
        await provider.release(1, {
          frames: providerFixture.completionFrames(["restored-second"]),
        });
      },
    },
    eventStep({ type: "agent_settled", aborted: false }),
  ];

  runEvidence.set(evidenceKey(cell.endpoint, cell.variantId), { provider });

  return {
    productExecutions: [
      { arguments: firstArgs, rpcSteps: firstSteps },
      { arguments: baseArgs, rpcSteps: secondSteps },
    ],
  };
}

function outputRecords(stdout) {
  return String(stdout ?? "")
    .split(/\r?\n/u)
    .filter(Boolean)
    .map((line) => JSON.parse(line));
}

function findVariant(records) {
  const id = records.find((record) => record.id?.startsWith("c05-03:"))?.id;
  return typeof id === "string" ? id.split(":", 3)[1] : null;
}

function responseById(records, variant, operation) {
  return records.find(
    (record) => record.type === "response" && record.id === commandId(variant, operation),
  );
}

function requestToolNames(request) {
  const tools = request?.body?.tools;
  if (!Array.isArray(tools)) return [];
  return tools
    .map((tool) => tool?.function?.name ?? tool?.name)
    .filter((name) => typeof name === "string")
    .sort();
}

export async function projectSelectionPersistence(result) {
  const executions = Array.isArray(result.executions) ? result.executions : [];
  const firstRecords = executions[0] ? outputRecords(executions[0].stdout) : [];
  const secondRecords = executions[1] ? outputRecords(executions[1].stdout) : [];
  const variant = findVariant(firstRecords) ?? findVariant(secondRecords);
  const stored = variant === null ? undefined : runEvidence.get(evidenceKey(result.endpoint, variant));
  const history = stored?.provider?.history() ?? [];

  const stateFirst = variant === null ? undefined : responseById(firstRecords, variant, "state-first")?.data;
  const stateReopen = variant === null ? undefined : responseById(secondRecords, variant, "state-reopen")?.data;
  const firstTools = requestToolNames(history[0]);
  const reopenedTools = requestToolNames(history[1]);
  const reopenedModelId = stateReopen?.model?.id ?? null;
  const requestedModelId = history[1]?.body?.model ?? null;
  const reopenedThinkingLevel = stateReopen?.thinkingLevel ?? null;

  const healthy = result.outcome?.status === "exited" &&
    result.outcome?.exitCode === 0 &&
    executions.length === 2 &&
    executions.every((execution) =>
      execution.outcome?.status === "exited" && execution.outcome?.exitCode === 0
    ) &&
    history.length === 2;

  const variantMatched = variant === "model-selection-persistence"
    ? stateFirst?.model?.id === "fixture-model-alt" &&
      reopenedModelId === "fixture-model-alt" &&
      requestedModelId === "fixture-model-alt"
    : variant === "thinking-selection-persistence"
      ? stateFirst?.thinkingLevel === "high" && reopenedThinkingLevel === "high"
      : variant === "tool-selection-persistence"
        ? firstTools.join(",") === "grep,read" && reopenedTools.join(",") === "grep,read"
        : false;

  return {
    variant,
    succeeded: healthy && variantMatched,
    reopened: {
      modelId: reopenedModelId,
      requestedModelId,
      thinkingLevel: reopenedThinkingLevel,
      toolNames: reopenedTools,
    },
  };
}

export const C05_03 = {
  createScenario({ cell }) {
    if (!variants.has(cell.variantId)) {
      throw new Error(`Unsupported C05-03 variant ${cell.variantId}`);
    }
    return {
      cell,
      mode: "rpc",
      arguments: [],
      environment: {},
      timeoutMs: 20_000,
      maxOutputBytes: 512 * 1024,
      normalizers: ["generated-uuids", "timestamps", "loopback-ports"],
      normalizerContext: {},
      comparisonContract: {
        contract: "model, thinking-level, and tool selection persistence across session reopen",
      },
      regressionReference: "crates/pi-session/src/runtime/selection_intent.rs",
      prepareExport: "prepareSelectionPersistence",
      projectorExport: "projectSelectionPersistence",
    };
  },
};
