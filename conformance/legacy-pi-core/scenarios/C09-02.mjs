import { fileURLToPath } from "node:url";

import {
  checkMonotonicLifecycle,
  extractAssistantTextFromRecords,
  parseNdjsonLines,
} from "../drivers/frontend.mjs";

const VARIANTS = new Set([
  "ndjson-ordering",
  "ndjson-terminal-fields",
]);

const UTF8_CHUNKS = ["C09_02_", "你好", "🚀", "_END"];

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

export async function prepareNdjsonFrontend({ sandbox, registry, cell, fixtures }) {
  if (!VARIANTS.has(cell.variantId)) {
    throw new Error(`Unsupported C09-02 variant ${cell.variantId}`);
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
      ],
    },
  });
  await catalog.writePrioritySettings(sandbox.agentDir, {
    defaultProvider: "fixture",
    defaultModel: "fixture-model",
  });

  provider.awaitRequest(0).then(
    () => provider.release(0, {
      frames: providerFixture.completionFrames(UTF8_CHUNKS, {
        usage: { prompt_tokens: 12, completion_tokens: 5, total_tokens: 17 },
      }),
    }),
    () => {},
  );

  const args = ["--no-session", "--no-approve", "--no-extensions", "--no-mcp"];
  if (cell.endpoint === "legacy-node") {
    args.push("--agent-dir", sandbox.agentDir);
  }
  args.push(`Run C09-02 ${cell.variantId}.`);

  return { arguments: args };
}

export async function projectNdjsonFrontend(result) {
  const { records, allLinesValidJson } = parseNdjsonLines(result.stdout);
  const agentEnds = records.filter((r) => r?.type === "agent_end");
  const assistantEnds = records.filter(
    (r) => r?.type === "message_end" && r.message?.role === "assistant",
  );
  const finalAssistant = assistantEnds.at(-1)?.message ?? null;
  const text = extractAssistantTextFromRecords(records);

  return {
    succeeded: result.outcome?.status === "exited" && result.outcome?.exitCode === 0,
    allLinesValidJson,
    singleTerminalAgentEnd: agentEnds.length === 1,
    lifecycleOrderValid: checkMonotonicLifecycle(records),
    utf8TextPreserved: text === UTF8_CHUNKS.join(""),
    hasTerminalStopReason:
      typeof finalAssistant?.stopReason === "string" && finalAssistant.stopReason.length > 0,
    hasTerminalUsage:
      finalAssistant?.usage !== undefined &&
      finalAssistant?.usage !== null &&
      typeof finalAssistant.usage === "object",
  };
}

export const C09_02 = {
  id: "C09-02",
  createScenario({ cell }) {
    if (!VARIANTS.has(cell.variantId)) {
      throw new Error(`Unsupported C09-02 variant ${cell.variantId}`);
    }
    return {
      id: `C09-02-${cell.variantId}`,
      cell,
      mode: "json",
      modulePath: fileURLToPath(import.meta.url),
      prepareExport: "prepareNdjsonFrontend",
      projectorExport: "projectNdjsonFrontend",
      arguments: [],
    };
  },
};
