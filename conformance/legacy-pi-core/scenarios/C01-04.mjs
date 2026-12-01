import { writeFile } from "node:fs/promises";
import { join } from "node:path";

const variants = new Set([
  "no-extensions",
  "no-mcp",
  "no-tools",
  "offline",
  "malformed-optional-config",
]);
const runEvidence = new Map();

function evidenceKey(endpoint, variant) {
  return `${endpoint}\0${variant}`;
}

function commandId(variant, operation) {
  return `c01-04:${variant}:${operation}`;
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

export async function prepareLaunchFlags({ sandbox, registry, cell, fixtures }) {
  if (!variants.has(cell.variantId)) {
    throw new Error(`Unsupported C01-04 variant ${cell.variantId}`);
  }
  const providerFixture = await scriptedProvider(fixtures);
  const provider = await providerFixture.ScriptedTurnServer.start();
  registry.registerCloseable(provider);
  const arguments_ = await providerFixture.configureScriptedProvider({
    sandbox,
    endpoint: cell.endpoint,
    baseUrl: provider.baseUrl,
  });

  if (cell.variantId === "no-extensions") {
    arguments_.push("--no-extensions");
  } else if (cell.variantId === "no-mcp") {
    await writeFile(join(sandbox.agentDir, "mcp.json"), "{ malformed mcp config");
    arguments_.push("--no-mcp");
  } else if (cell.variantId === "no-tools") {
    arguments_.push("--no-tools");
  } else if (cell.variantId === "offline") {
    arguments_.push("--offline");
  } else if (cell.variantId === "malformed-optional-config") {
    await writeFile(join(sandbox.agentDir, "settings.json"), "{ invalid optional settings");
  }

  runEvidence.set(evidenceKey(cell.endpoint, cell.variantId), { provider });

  return {
    arguments: arguments_,
    rpcSteps: [
      responseStep({ type: "get_state", id: commandId(cell.variantId, "state") }),
      responseStep({
        type: "prompt",
        id: commandId(cell.variantId, "prompt"),
        message: `Verify launch flag variant ${cell.variantId}.`,
      }),
      {
        control: async () => {
          await provider.awaitRequest(0);
          await provider.release(0, {
            frames: providerFixture.completionFrames([`flag-${cell.variantId}-ok`]),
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

function findVariant(records) {
  const id = records.find((record) => record.id?.startsWith("c01-04:"))?.id;
  return typeof id === "string" ? id.split(":", 3)[1] : null;
}

export async function projectLaunchFlags(result) {
  const records = outputRecords(result.stdout);
  const variant = findVariant(records);
  const stored = variant === null ? undefined : runEvidence.get(evidenceKey(result.endpoint, variant));
  const history = stored?.provider?.history() ?? [];
  const tools = Array.isArray(history[0]?.body?.tools) ? history[0].body.tools : [];
  const settled = records.filter((record) => record.type === "agent_settled");
  const healthy = result.outcome?.status === "exited" && result.outcome?.exitCode === 0;
  const toolsMatch = variant === "no-tools" ? tools.length === 0 : tools.length > 0;

  return {
    variant,
    succeeded: healthy &&
      variants.has(variant) &&
      history.length === 1 &&
      settled.length === 1 &&
      settled[0].aborted === false &&
      toolsMatch,
    providerToolCount: tools.length,
    providerRequestCount: history.length,
  };
}

export const C01_04 = {
  createScenario({ cell }) {
    if (!variants.has(cell.variantId)) {
      throw new Error(`Unsupported C01-04 variant ${cell.variantId}`);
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
        contract: "distinct disable flags, offline mode, and malformed optional config handling",
      },
      regressionReference: "apps/pi-cli/src/config.rs",
      prepareExport: "prepareLaunchFlags",
      projectorExport: "projectLaunchFlags",
    };
  },
};
