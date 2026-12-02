import { writeFile } from "node:fs/promises";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

const VARIANTS = new Set([
  "expired-session-replacement",
  "lazy-reconnect",
  "explicit-reconnect",
  "shutdown-cleanup",
]);

const runEvidence = new Map();

function evidenceKey(endpoint, variant) {
  return `${endpoint}\0${variant}`;
}

function commandId(variant, operation) {
  return `c08-05:${variant}:${operation}`;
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
    if (record?.type === "response" && typeof record.id === "string" && record.id.startsWith("c08-05:")) {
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

export async function prepareMcpLifecycleCleanup({ sandbox, registry, cell, fixtures }) {
  if (!VARIANTS.has(cell.variantId)) {
    throw new Error(`Unsupported C08-05 variant ${cell.variantId}`);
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

  const evidenceState = {
    provider,
    httpServer,
    sessionsBeforeIdleExpiry: 0,
    sessionsAfterIdleExpiry: 0,
  };
  runEvidence.set(evidenceKey(cell.endpoint, cell.variantId), evidenceState);

  if (cell.variantId === "shutdown-cleanup") {
    return {
      arguments: args,
      rpcSteps: [
        responseStep({
          type: "prompt",
          id: commandId(cell.variantId, "turn-1"),
          message: "Invoke tool before clean shutdown.",
        }),
        {
          control: async () => {
            await provider.awaitRequest(0);
            await provider.release(0, {
              frames: providerFixture.toolCallFrames([
                {
                  id: "call-shutdown-1",
                  name: "mcp__demo__c08_echo",
                  arguments: { text: "C08_05_SHUTDOWN_OK" },
                },
              ]),
            });
            await provider.awaitRequest(1);
            await provider.release(1, {
              frames: providerFixture.completionFrames(["shutdown-ready"]),
            });
          },
        },
        eventStep({ type: "agent_settled", aborted: false }),
      ],
    };
  }

  if (cell.variantId === "lazy-reconnect") {
    return {
      arguments: args,
      rpcSteps: [
        responseStep({
          type: "prompt",
          id: commandId(cell.variantId, "turn-1"),
          message: "Establish session before expiry.",
        }),
        {
          control: async () => {
            await provider.awaitRequest(0);
            await provider.release(0, {
              frames: providerFixture.toolCallFrames([
                {
                  id: "call-lazy-1",
                  name: "mcp__demo__c08_echo",
                  arguments: { text: "lazy-1" },
                },
              ]),
            });
            await provider.awaitRequest(1);
            await provider.release(1, {
              frames: providerFixture.completionFrames(["lazy-1-done"]),
            });
          },
        },
        eventStep({ type: "agent_settled", aborted: false }),
        {
          control: async () => {
            evidenceState.sessionsBeforeIdleExpiry = httpServer.sessions().length;
            httpServer.expireAllSessions();
            evidenceState.sessionsAfterIdleExpiry = httpServer.sessions().length;
          },
        },
        responseStep({
          type: "get_state",
          id: commandId(cell.variantId, "state-while-idle"),
        }),
      ],
    };
  }

  // expired-session-replacement and explicit-reconnect:
  // turn 1 runs on session 1 -> expireAllSessions() -> turn 2 triggers 404 -> replacement session succeeds.
  return {
    arguments: args,
    rpcSteps: [
      responseStep({
        type: "prompt",
        id: commandId(cell.variantId, "turn-1"),
        message: "Establish initial MCP session.",
      }),
      {
        control: async () => {
          await provider.awaitRequest(0);
          await provider.release(0, {
            frames: providerFixture.toolCallFrames([
              {
                id: "call-s1",
                name: "mcp__demo__c08_echo",
                arguments: { text: "session-1-ok" },
              },
            ]),
          });
          await provider.awaitRequest(1);
          await provider.release(1, {
            frames: providerFixture.completionFrames(["turn-1-done"]),
          });
        },
      },
      eventStep({ type: "agent_settled", aborted: false }),
      {
        control: async () => {
          httpServer.expireAllSessions();
        },
      },
      responseStep({
        type: "prompt",
        id: commandId(cell.variantId, "turn-2"),
        message: "Call tool after session expiry.",
      }),
      {
        control: async () => {
          await provider.awaitRequest(2);
          await provider.release(2, {
            frames: providerFixture.toolCallFrames([
              {
                id: "call-s2",
                name: "mcp__demo__c08_echo",
                arguments: { text: "C08_05_POST_EXPIRY_OK" },
              },
            ]),
          });
          await provider.awaitRequest(3);
          await provider.release(3, {
            frames: providerFixture.completionFrames(["turn-2-done"]),
          });
        },
      },
      eventStep({ type: "agent_settled", aborted: false }),
    ],
  };
}

export async function projectMcpLifecycleCleanup(result) {
  const records = outputRecords(result.stdout);
  const variant = findVariant(records);
  const key = variant === null ? null : evidenceKey(result.endpoint, variant);
  const evidence = key === null ? undefined : runEvidence.get(key);
  if (key !== null) runEvidence.delete(key);

  const history = evidence ? evidence.provider.history() : [];
  const lastToolText = history.length > 0 ? extractToolResultsText(history.at(-1).body) : "";
  const sessions = evidence ? evidence.httpServer.sessions() : [];

  return {
    succeeded: result.outcome?.status === "exited" && result.outcome?.exitCode === 0,
    sessionReplaced: sessions.length >= 2,
    idleDidNotReconnectEagerly:
      evidence !== undefined &&
      evidence.sessionsBeforeIdleExpiry >= 1 &&
      evidence.sessionsAfterIdleExpiry === evidence.sessionsBeforeIdleExpiry &&
      sessions.length === evidence.sessionsBeforeIdleExpiry,
    postExpiryToolSucceeded: lastToolText.includes("C08_05_POST_EXPIRY_OK"),
    toolSucceeded: lastToolText.includes("C08_05_SHUTDOWN_OK"),
    openStreamsAtExit: evidence ? evidence.httpServer.openStreams() : -1,
  };
}

export const C08_05 = {
  id: "C08-05",
  createScenario({ cell }) {
    if (!VARIANTS.has(cell.variantId)) {
      throw new Error(`Unsupported C08-05 variant ${cell.variantId}`);
    }
    return {
      id: `C08-05-${cell.variantId}`,
      cell,
      mode: "rpc",
      modulePath: fileURLToPath(import.meta.url),
      prepareExport: "prepareMcpLifecycleCleanup",
      projectorExport: "projectMcpLifecycleCleanup",
      arguments: [],
    };
  },
};
