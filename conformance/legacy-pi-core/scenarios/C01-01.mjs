const runEvidence = new Map();

function evidenceKey(endpoint, variant) {
  return `${endpoint}\0${variant}`;
}

function commandId(operation) {
  return `c01-01:clean-isolated-launch:${operation}`;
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
    typeof supplied?.configureScriptedProvider === "function" &&
    typeof supplied?.completionFrames === "function"
  ) {
    return supplied;
  }
  return import(new URL("../fixtures/provider-script.mjs", import.meta.url));
}

export async function prepareCleanLaunch({ sandbox, registry, cell, fixtures }) {
  if (cell.variantId !== "clean-isolated-launch") {
    throw new Error(`Unsupported C01-01 variant ${cell.variantId}`);
  }
  const providerFixture = await scriptedProvider(fixtures);
  const provider = await providerFixture.ScriptedTurnServer.start();
  registry.registerCloseable(provider);
  const arguments_ = await providerFixture.configureScriptedProvider({
    sandbox,
    endpoint: cell.endpoint,
    baseUrl: provider.baseUrl,
  });

  runEvidence.set(evidenceKey(cell.endpoint, cell.variantId), { provider });

  return {
    arguments: arguments_,
    rpcSteps: [
      responseStep({ type: "get_state", id: commandId("state") }),
      responseStep({ type: "get_commands", id: commandId("commands") }),
      responseStep({
        type: "prompt",
        id: commandId("prompt"),
        message: "Confirm clean isolated launch.",
      }),
      {
        control: async () => {
          await provider.awaitRequest(0);
          await provider.release(0, {
            frames: providerFixture.completionFrames(["clean-launch-ok"]),
          });
        },
      },
      eventStep({ type: "agent_settled", aborted: false }),
    ],
  };
}

function outputRecords(stdout) {
  return String(stdout ?? "")
    .split(/\r?\n/u)
    .filter(Boolean)
    .map((line) => JSON.parse(line));
}

function responseById(records, operation) {
  return records.find((record) => record.type === "response" && record.id === commandId(operation));
}

export async function projectCleanLaunch(result) {
  const records = outputRecords(result.stdout);
  const stored = runEvidence.get(evidenceKey(result.endpoint, "clean-isolated-launch"));
  const history = stored?.provider?.history() ?? [];
  const state = responseById(records, "state")?.data;
  const commands = responseById(records, "commands")?.data?.commands ?? [];
  const settled = records.filter((record) => record.type === "agent_settled");
  const healthy = result.outcome?.status === "exited" && result.outcome?.exitCode === 0;
  const modelId = state?.model?.id ?? null;

  return {
    variant: "clean-isolated-launch",
    succeeded: healthy &&
      modelId === "fixture-model" &&
      Array.isArray(commands) &&
      history.length === 1 &&
      settled.length === 1 &&
      settled[0].aborted === false,
    modelId,
    providerRequestCount: history.length,
    settled: settled.length === 1 && settled[0].aborted === false,
  };
}

export const C01_01 = {
  createScenario({ cell }) {
    if (cell.variantId !== "clean-isolated-launch") {
      throw new Error(`Unsupported C01-01 variant ${cell.variantId}`);
    }
    return {
      cell,
      mode: "rpc",
      arguments: [],
      environment: {},
      timeoutMs: 15_000,
      maxOutputBytes: 512 * 1024,
      normalizers: ["temp-paths", "timestamps"],
      normalizerContext: {},
      comparisonContract: {
        contract: "clean isolated launch with deterministic agent directory and settings",
      },
      regressionReference: "apps/pi-cli/src/config.rs",
      prepareExport: "prepareCleanLaunch",
      projectorExport: "projectCleanLaunch",
    };
  },
};
