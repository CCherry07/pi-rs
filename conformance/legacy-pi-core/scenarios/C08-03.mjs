import { writeFile } from "node:fs/promises";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

const VARIANTS = new Set([
  "protocol-authority",
  "session-authority",
  "resume-authority",
  "cancellation-authority",
]);

const runEvidence = new Map();

function evidenceKey(endpoint, variant) {
  return `${endpoint}\0${variant}`;
}

function commandId(variant, operation) {
  return `c08-03:${variant}:${operation}`;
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
    if (record?.type === "response" && typeof record.id === "string" && record.id.startsWith("c08-03:")) {
      const [, variant] = record.id.split(":");
      if (VARIANTS.has(variant)) return variant;
    }
  }
  return null;
}

export async function prepareMcpAuthority({ sandbox, registry, cell, fixtures }) {
  if (!VARIANTS.has(cell.variantId)) {
    throw new Error(`Unsupported C08-03 variant ${cell.variantId}`);
  }
  const providerFixture = await scriptedProvider(fixtures);
  const catalog = await catalogFixture(fixtures);
  const mcp = await mcpFixture(fixtures);
  const provider = await providerFixture.ScriptedTurnServer.start();
  registry.registerCloseable(provider);
  const httpServer = await mcp.McpHttpServer.start({ responseMode: "sse" });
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

  return {
    arguments: args,
    rpcSteps: [
      responseStep({
        type: "prompt",
        id: commandId(cell.variantId, "prompt"),
        message: `Invoke MCP tool for ${cell.variantId}.`,
      }),
      {
        control: async () => {
          await provider.awaitRequest(0);
          await provider.release(0, {
            frames: providerFixture.toolCallFrames([
              {
                id: `call-${cell.variantId}`,
                name: "mcp__demo__c08_echo",
                arguments: { text: `authority-${cell.variantId}` },
              },
            ]),
          });
          await provider.awaitRequest(1);
          await provider.release(1, {
            frames: providerFixture.completionFrames([`${cell.variantId}-ok`]),
          });
        },
      },
      eventStep({ type: "agent_settled", aborted: false }),
    ],
  };
}

export async function projectMcpAuthority(result) {
  const records = outputRecords(result.stdout);
  const variant = findVariant(records);
  const key = variant === null ? null : evidenceKey(result.endpoint, variant);
  const evidence = key === null ? undefined : runEvidence.get(key);
  if (key !== null) runEvidence.delete(key);

  const httpRequests = evidence ? evidence.httpServer.requests() : [];
  const toolCallReqs = httpRequests.filter((r) => r.rpcMethod === "tools/call");
  const sessions = evidence ? evidence.httpServer.sessions() : [];
  const firstSession = sessions[0] ?? null;

  return {
    succeeded: result.outcome?.status === "exited" && result.outcome?.exitCode === 0,
    negotiatedProtocolUsed: toolCallReqs.some(
      (r) => typeof r.protocolVersion === "string" && r.protocolVersion.length > 0,
    ),
    capturedSessionUsed:
      firstSession !== null && toolCallReqs.some((r) => r.sessionId === firstSession),
    openStreamsAtExit: evidence ? evidence.httpServer.openStreams() : -1,
  };
}

export const C08_03 = {
  id: "C08-03",
  createScenario({ cell }) {
    if (!VARIANTS.has(cell.variantId)) {
      throw new Error(`Unsupported C08-03 variant ${cell.variantId}`);
    }
    return {
      id: `C08-03-${cell.variantId}`,
      cell,
      mode: "rpc",
      modulePath: fileURLToPath(import.meta.url),
      prepareExport: "prepareMcpAuthority",
      projectorExport: "projectMcpAuthority",
      arguments: [],
    };
  },
};
