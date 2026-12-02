import { writeFile } from "node:fs/promises";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

const VARIANTS = new Set([
  "partial-startup",
  "exposure-policy",
  "schema-projection",
]);

const runEvidence = new Map();

function evidenceKey(endpoint, variant) {
  return `${endpoint}\0${variant}`;
}

function commandId(variant, operation) {
  return `c08-02:${variant}:${operation}`;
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
    typeof supplied?.completionFrames === "function" &&
    typeof supplied?.toolCallFrames === "function"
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

async function mcpFixture(fixtures) {
  const supplied = fixtures?.["mcp-servers"];
  if (typeof supplied?.McpHttpServer?.start === "function") {
    return supplied;
  }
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
    if (record?.type === "response" && typeof record.id === "string" && record.id.startsWith("c08-02:")) {
      const [, variant] = record.id.split(":");
      if (VARIANTS.has(variant)) {
        return variant;
      }
    }
  }
  return null;
}

function extractTools(body) {
  if (!body || !Array.isArray(body.tools)) return [];
  return body.tools.map((tool) => ({
    name: tool?.function?.name ?? tool?.name ?? null,
    parameters: tool?.function?.parameters ?? tool?.parameters ?? null,
  }));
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

export async function prepareConfiguredMcpPolicy({ sandbox, registry, cell, fixtures }) {
  if (!VARIANTS.has(cell.variantId)) {
    throw new Error(`Unsupported C08-02 variant ${cell.variantId}`);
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

  let mcpServers = {};
  if (cell.variantId === "partial-startup") {
    mcpServers = {
      healthy: {
        url: httpServer.url,
        exposure: "direct",
      },
      broken: {
        command: "/nonexistent/c08-missing-mcp-binary",
        exposure: "direct",
      },
    };
  } else if (cell.variantId === "exposure-policy") {
    mcpServers = {
      demo: {
        url: httpServer.url,
        exposure: "direct",
        toolExposure: {
          "c08_secret_*": "hidden",
          "*": "direct",
        },
      },
    };
  } else {
    mcpServers = {
      demo: {
        url: httpServer.url,
        exposure: "direct",
      },
    };
  }

  await writeFile(
    join(sandbox.agentDir, "mcp.json"),
    `${JSON.stringify({ version: 1, mcpServers }, null, 2)}\n`,
    "utf8",
  );

  const args = ["--no-session", "--no-approve"];
  if (cell.endpoint === "legacy-node") {
    args.push("--agent-dir", sandbox.agentDir);
  }

  runEvidence.set(evidenceKey(cell.endpoint, cell.variantId), { provider, httpServer });

  if (cell.variantId === "exposure-policy") {
    return {
      arguments: args,
      rpcSteps: [
        responseStep({
          type: "prompt",
          id: commandId(cell.variantId, "prompt"),
          message: "Inspect exposed MCP tools.",
        }),
        {
          control: async () => {
            await provider.awaitRequest(0);
            await provider.release(0, {
              frames: providerFixture.completionFrames(["exposure-checked"]),
            });
          },
        },
        eventStep({ type: "agent_settled", aborted: false }),
      ],
    };
  }

  const targetTool =
    cell.variantId === "partial-startup"
      ? "mcp__healthy__c08_echo"
      : "mcp__demo__c08_echo";

  return {
    arguments: args,
    rpcSteps: [
      responseStep({
        type: "prompt",
        id: commandId(cell.variantId, "prompt"),
        message: `Invoke ${targetTool} for ${cell.variantId}.`,
      }),
      {
        control: async () => {
          await provider.awaitRequest(0);
          await provider.release(0, {
            frames: providerFixture.toolCallFrames([
              {
                id: `call-${cell.variantId}`,
                name: targetTool,
                arguments: { text: `c08-02-${cell.variantId}` },
              },
            ]),
          });
          await provider.awaitRequest(1);
          await provider.release(1, {
            frames: providerFixture.completionFrames([`${cell.variantId}-done`]),
          });
        },
      },
      eventStep({ type: "agent_settled", aborted: false }),
    ],
  };
}

export async function projectConfiguredMcpPolicy(result) {
  const records = outputRecords(result.stdout);
  const variant = findVariant(records);
  const key = variant === null ? null : evidenceKey(result.endpoint, variant);
  const evidence = key === null ? undefined : runEvidence.get(key);
  if (key !== null) {
    runEvidence.delete(key);
  }

  const history = evidence ? evidence.provider.history() : [];
  const tools = history[0] ? extractTools(history[0].body) : [];
  const toolNames = tools.map((t) => t.name);
  const demoEcho = tools.find((t) => t.name === "mcp__demo__c08_echo");
  const toolResultText = history[1] ? extractToolResultsText(history[1].body) : "";

  return {
    succeeded: result.outcome?.status === "exited" && result.outcome?.exitCode === 0,
    healthyToolDeclared: toolNames.includes("mcp__healthy__c08_echo"),
    healthyToolInvokedOk: toolResultText.includes("c08-02-partial-startup"),
    directToolDeclared: toolNames.includes("mcp__demo__c08_echo"),
    hiddenToolDeclared: toolNames.includes("mcp__demo__c08_secret_hidden"),
    inputSchemaHasTextRequired:
      demoEcho?.parameters?.properties?.text?.type === "string" &&
      Array.isArray(demoEcho?.parameters?.required) &&
      demoEcho.parameters.required.includes("text"),
    structuredResultObserved:
      toolResultText.includes("c08-02-schema-projection") &&
      toolResultText.includes("callCount"),
  };
}

export const C08_02 = {
  id: "C08-02",
  createScenario({ cell }) {
    if (!VARIANTS.has(cell.variantId)) {
      throw new Error(`Unsupported C08-02 variant ${cell.variantId}`);
    }
    return {
      id: `C08-02-${cell.variantId}`,
      cell,
      mode: "rpc",
      modulePath: fileURLToPath(import.meta.url),
      prepareExport: "prepareConfiguredMcpPolicy",
      projectorExport: "projectConfiguredMcpPolicy",
      arguments: [],
    };
  },
};
