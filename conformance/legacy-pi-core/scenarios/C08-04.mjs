import { writeFile } from "node:fs/promises";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

const VARIANTS = new Set([
  "safe-resource-retry",
  "no-tool-replay",
]);

const runEvidence = new Map();

function evidenceKey(endpoint, variant) {
  return `${endpoint}\0${variant}`;
}

function commandId(variant, operation) {
  return `c08-04:${variant}:${operation}`;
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
  if (typeof supplied?.ScriptedTurnServer?.start === "function") return supplied;
  return import(new URL("../fixtures/provider-script.mjs", import.meta.url));
}

async function catalogFixture(fixtures) {
  const supplied = fixtures?.["model-catalog"];
  if (typeof supplied?.writeModelsCatalog === "function") return supplied;
  return import(new URL("../fixtures/model-catalog.mjs", import.meta.url));
}

async function mcpFixture(fixtures) {
  const supplied = fixtures?.["mcp-servers"];
  if (typeof supplied?.McpHttpServer?.start === "function") return supplied;
  return import(new URL("../fixtures/mcp-servers.mjs", import.meta.url));
}

function outputRecords(stdout) {
  return String(stdout ?? "")
    .split(/\r?\n/)
    .map((line) => line.trim())
    .filter((line) => line.length > 0)
    .map((line) => {
      try {
        return JSON.parse(line);
      } catch {
        return null;
      }
    })
    .filter((record) => record !== null);
}

function findVariant(records) {
  for (const record of records) {
    if (record?.type === "response" && typeof record.id === "string" && record.id.startsWith("c08-04:")) {
      const [, variant] = record.id.split(":");
      if (VARIANTS.has(variant)) return variant;
    }
  }
  return null;
}

function extractToolResultsText(body) {
  if (!body || !Array.isArray(body.messages)) return "";
  return body.messages
    .filter((msg) => msg?.role === "tool")
    .map((msg) => {
      if (typeof msg.content === "string") return msg.content;
      if (Array.isArray(msg.content)) {
        return msg.content.map((p) => (typeof p?.text === "string" ? p.text : "")).join("");
      }
      return "";
    })
    .join("\n");
}

export async function prepareMcpRecoveryPolicy({ sandbox, registry, cell, fixtures }) {
  if (!VARIANTS.has(cell.variantId)) {
    throw new Error(`Unsupported C08-04 variant ${cell.variantId}`);
  }
  const providerFixture = await scriptedProvider(fixtures);
  const catalog = await catalogFixture(fixtures);
  const mcp = await mcpFixture(fixtures);
  const provider = await providerFixture.ScriptedTurnServer.start();
  registry.registerCloseable(provider);
  const httpServer = await mcp.McpHttpServer.start({ responseMode: "json" });
  registry.registerCloseable(httpServer);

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
  await writeFile(
    join(sandbox.agentDir, "mcp.json"),
    `${JSON.stringify({ version: 1, mcpServers: { demo: { url: httpServer.url, exposure: "direct" } } }, null, 2)}\n`,
    "utf8",
  );

  const args = ["--no-session", "--no-approve"];
  if (cell.endpoint === "legacy-node") {
    args.push("--agent-dir", sandbox.agentDir);
  }

  runEvidence.set(evidenceKey(cell.endpoint, cell.variantId), { provider, httpServer });

  if (cell.variantId === "no-tool-replay") {
    return {
      arguments: args,
      rpcSteps: [
        responseStep({
          type: "prompt",
          id: commandId(cell.variantId, "prompt"),
          message: "Invoke ambiguous tool call once.",
        }),
        {
          control: async () => {
            await provider.awaitRequest(0);
            httpServer.dropNextToolCall();
            await provider.release(0, {
              frames: providerFixture.toolCallFrames([
                {
                  id: "call-no-replay-1",
                  name: "mcp__demo__c08_echo",
                  arguments: { text: "side-effect-once" },
                },
              ]),
            });
            await provider.awaitRequest(1);
            await provider.release(1, {
              frames: providerFixture.completionFrames(["handled-ambiguous-failure"]),
            });
          },
        },
        eventStep({ type: "agent_settled", aborted: false }),
      ],
    };
  }

  // safe-resource-retry: drop first call, then verify subsequent call recovers cleanly.
  return {
    arguments: args,
    rpcSteps: [
      responseStep({
        type: "prompt",
        id: commandId(cell.variantId, "turn-1"),
        message: "Trigger transport drop.",
      }),
      {
        control: async () => {
          await provider.awaitRequest(0);
          httpServer.dropNextToolCall();
          await provider.release(0, {
            frames: providerFixture.toolCallFrames([
              {
                id: "call-drop-1",
                name: "mcp__demo__c08_echo",
                arguments: { text: "dropped-once" },
              },
            ]),
          });
          await provider.awaitRequest(1);
          await provider.release(1, {
            frames: providerFixture.completionFrames(["drop-observed"]),
          });
        },
      },
      eventStep({ type: "agent_settled", aborted: false }),
      responseStep({
        type: "prompt",
        id: commandId(cell.variantId, "turn-2"),
        message: "Confirm transport recovered.",
      }),
      {
        control: async () => {
          await provider.awaitRequest(2);
          await provider.release(2, {
            frames: providerFixture.toolCallFrames([
              {
                id: "call-recover-2",
                name: "mcp__demo__c08_echo",
                arguments: { text: "C08_04_RECOVERED_OK" },
              },
            ]),
          });
          await provider.awaitRequest(3);
          await provider.release(3, {
            frames: providerFixture.completionFrames(["recovered-ok"]),
          });
        },
      },
      eventStep({ type: "agent_settled", aborted: false }),
    ],
  };
}

export async function projectMcpRecoveryPolicy(result) {
  const records = outputRecords(result.stdout);
  const variant = findVariant(records);
  const key = variant === null ? null : evidenceKey(result.endpoint, variant);
  const evidence = key === null ? undefined : runEvidence.get(key);
  if (key !== null) runEvidence.delete(key);

  const history = evidence ? evidence.provider.history() : [];
  const lastToolText = history.length > 0 ? extractToolResultsText(history.at(-1).body) : "";

  return {
    succeeded: result.outcome?.status === "exited" && result.outcome?.exitCode === 0,
    toolCallCount: evidence ? evidence.httpServer.toolCalls().length : -1,
    recoveredAfterDrop: lastToolText.includes("C08_04_RECOVERED_OK"),
  };
}

export const C08_04 = {
  id: "C08-04",
  createScenario({ cell }) {
    if (!VARIANTS.has(cell.variantId)) {
      throw new Error(`Unsupported C08-04 variant ${cell.variantId}`);
    }
    return {
      id: `C08-04-${cell.variantId}`,
      cell,
      mode: "rpc",
      modulePath: fileURLToPath(import.meta.url),
      prepareExport: "prepareMcpRecoveryPolicy",
      projectorExport: "projectMcpRecoveryPolicy",
      arguments: [],
    };
  },
};
