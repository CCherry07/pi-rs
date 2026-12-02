import { mkdir, writeFile } from "node:fs/promises";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

const VARIANTS = new Set([
  "configured-stdio",
  "configured-http-json",
  "configured-http-sse",
  "path-semantics",
  "caller-headers",
]);

const runEvidence = new Map();

function evidenceKey(endpoint, variant) {
  return `${endpoint}\0${variant}`;
}

function commandId(variant, operation) {
  return `c08-01:${variant}:${operation}`;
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
  if (typeof supplied?.McpHttpServer?.start === "function" && supplied?.MCP_STDIO_SERVER_PATH) {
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
    if (record?.type === "response" && typeof record.id === "string" && record.id.startsWith("c08-01:")) {
      const [, variant] = record.id.split(":");
      if (VARIANTS.has(variant)) {
        return variant;
      }
    }
  }
  return null;
}

function extractToolNames(body) {
  if (!body || !Array.isArray(body.tools)) return [];
  return body.tools
    .map((tool) => tool?.function?.name ?? tool?.name ?? null)
    .filter((name) => typeof name === "string");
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

export async function prepareConfiguredMcp({ sandbox, registry, cell, fixtures }) {
  if (!VARIANTS.has(cell.variantId)) {
    throw new Error(`Unsupported C08-01 variant ${cell.variantId}`);
  }
  const providerFixture = await scriptedProvider(fixtures);
  const catalog = await catalogFixture(fixtures);
  const mcp = await mcpFixture(fixtures);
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

  let httpServer = null;
  let mcpServers = {};
  if (cell.variantId === "configured-stdio") {
    mcpServers = {
      demo: {
        command: process.execPath,
        args: [mcp.MCP_STDIO_SERVER_PATH],
        exposure: "direct",
      },
    };
  } else if (cell.variantId === "path-semantics") {
    await mkdir(join(sandbox.cwd, "subproj"), { recursive: true });
    mcpServers = {
      demo: {
        command: process.execPath,
        args: [mcp.MCP_STDIO_SERVER_PATH],
        cwd: "subproj",
        exposure: "direct",
      },
    };
  } else {
    const responseMode = cell.variantId === "configured-http-sse" ? "sse" : "json";
    httpServer = await mcp.McpHttpServer.start({ responseMode });
    registry.registerCloseable(httpServer);
    mcpServers = {
      demo: {
        url: httpServer.url,
        exposure: "direct",
        ...(cell.variantId === "caller-headers"
          ? { headers: { "X-C08-Caller": "alpha-header" } }
          : {}),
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

  const echoText = `c08-01-${cell.variantId}`;
  runEvidence.set(evidenceKey(cell.endpoint, cell.variantId), {
    provider,
    httpServer,
    echoText,
  });

  return {
    arguments: args,
    rpcSteps: [
      responseStep({
        type: "prompt",
        id: commandId(cell.variantId, "prompt"),
        message: `Call demo MCP echo tool for ${cell.variantId}.`,
      }),
      {
        control: async () => {
          await provider.awaitRequest(0);
          await provider.release(0, {
            frames: providerFixture.toolCallFrames([
              {
                id: `call-${cell.variantId}`,
                name: "mcp__demo__c08_echo",
                arguments: { text: echoText },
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

export async function projectConfiguredMcp(result) {
  const records = outputRecords(result.stdout);
  const variant = findVariant(records);
  const key = variant === null ? null : evidenceKey(result.endpoint, variant);
  const evidence = key === null ? undefined : runEvidence.get(key);
  if (key !== null) {
    runEvidence.delete(key);
  }

  const history = evidence ? evidence.provider.history() : [];
  const toolNames = history[0] ? extractToolNames(history[0].body) : [];
  const toolResultText = history[1] ? extractToolResultsText(history[1].body) : "";
  const httpRequests = evidence?.httpServer ? evidence.httpServer.requests() : [];
  const callerHeaderReceived = httpRequests.some(
    (req) => String(req.headers?.["x-c08-caller"] ?? "") === "alpha-header",
  );

  return {
    succeeded: result.outcome?.status === "exited" && result.outcome?.exitCode === 0,
    requestCount: history.length,
    toolDeclared: toolNames.includes("mcp__demo__c08_echo"),
    toolInvokedOk: evidence ? toolResultText.includes(evidence.echoText) : false,
    relativeCwdMatched: toolResultText.replaceAll("\\", "/").includes("/subproj"),
    callerHeaderReceived,
  };
}

export const C08_01 = {
  id: "C08-01",
  createScenario({ cell }) {
    if (!VARIANTS.has(cell.variantId)) {
      throw new Error(`Unsupported C08-01 variant ${cell.variantId}`);
    }
    return {
      id: `C08-01-${cell.variantId}`,
      cell,
      mode: "rpc",
      modulePath: fileURLToPath(import.meta.url),
      prepareExport: "prepareConfiguredMcp",
      projectorExport: "projectConfiguredMcp",
      arguments: [],
    };
  },
};
