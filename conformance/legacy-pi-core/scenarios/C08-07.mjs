import { access, writeFile } from "node:fs/promises";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

const VARIANTS = new Set([
  "dynamic-registration",
  "configured-precedence",
  "scope-isolation",
  "observer-retirement",
]);

const runEvidence = new Map();

function evidenceKey(endpoint, variant) {
  return `${endpoint}\0${variant}`;
}

function commandId(variant, operation) {
  return `c08-07:${variant}:${operation}`;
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
    if (record?.type === "response" && typeof record.id === "string" && record.id.startsWith("c08-07:")) {
      const [, variant] = record.id.split(":");
      if (VARIANTS.has(variant)) return variant;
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

export async function prepareDynamicMcp({ sandbox, registry, cell, fixtures }) {
  if (!VARIANTS.has(cell.variantId)) {
    throw new Error(`Unsupported C08-07 variant ${cell.variantId}`);
  }
  const providerFixture = await scriptedProvider(fixtures);
  const catalog = await catalogFixture(fixtures);
  const mcp = await mcpFixture(fixtures);
  const provider = await providerFixture.ScriptedTurnServer.start();
  registry.registerCloseable(provider);
  const extServer = await mcp.McpHttpServer.start({
    responseMode: "json",
    serverName: "ext-mcp",
  });
  registry.registerCloseable(extServer);

  let diskServer = null;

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

  const extPath = join(sandbox.agentDir, `c08-07-${cell.variantId}.ts`);
  const mcpJsonPath = join(sandbox.agentDir, "mcp.json");

  if (cell.variantId === "dynamic-registration") {
    await writeFile(
      extPath,
      [
        "export default function (pi: any) {",
        `  pi.registerMcpServer("dyn", { url: ${JSON.stringify(extServer.url)}, exposure: "direct" });`,
        "}",
        "",
      ].join("\n"),
      "utf8",
    );
  } else if (cell.variantId === "configured-precedence") {
    diskServer = await mcp.McpHttpServer.start({
      responseMode: "json",
      serverName: "disk-winner",
    });
    registry.registerCloseable(diskServer);
    await writeFile(
      mcpJsonPath,
      `${JSON.stringify(
        {
          version: 1,
          mcpServers: {
            shared: { url: diskServer.url, exposure: "direct" },
          },
        },
        null,
        2,
      )}\n`,
      "utf8",
    );
    await writeFile(
      extPath,
      [
        "export default function (pi: any) {",
        `  pi.registerMcpServer("shared", { url: ${JSON.stringify(extServer.url)}, exposure: "direct" });`,
        "}",
        "",
      ].join("\n"),
      "utf8",
    );
  } else if (cell.variantId === "scope-isolation") {
    await writeFile(
      extPath,
      [
        "export default function (pi: any) {",
        '  pi.registerCommand("c08_add_dyn", {',
        '    description: "Dynamically register late MCP server",',
        "    async handler(_args: string, ctx: any) {",
        `      pi.registerMcpServer("late", { url: ${JSON.stringify(extServer.url)}, exposure: "direct" });`,
        "      await ctx.reload();",
        "    },",
        "  });",
        "}",
        "",
      ].join("\n"),
      "utf8",
    );
  } else {
    // observer-retirement
    await writeFile(
      extPath,
      [
        "export default function (pi: any) {",
        `  pi.registerMcpServer("dyn", { url: ${JSON.stringify(extServer.url)}, exposure: "direct" });`,
        '  pi.registerCommand("c08_remove_dyn", {',
        '    description: "Unregister dynamic MCP server",',
        "    async handler(_args: string, ctx: any) {",
        '      pi.unregisterMcpServer("dyn");',
        "      await ctx.reload();",
        "    },",
        "  });",
        "}",
        "",
      ].join("\n"),
      "utf8",
    );
  }

  const args = ["--no-session", "--no-approve", "-e", extPath];
  if (cell.endpoint === "legacy-node") {
    args.push("--agent-dir", sandbox.agentDir);
  }

  runEvidence.set(evidenceKey(cell.endpoint, cell.variantId), {
    provider,
    extServer,
    diskServer,
    mcpJsonPath,
  });

  if (cell.variantId === "dynamic-registration") {
    return {
      arguments: args,
      rpcSteps: [
        responseStep({
          type: "prompt",
          id: commandId(cell.variantId, "prompt"),
          message: "Invoke dynamic MCP tool.",
        }),
        {
          control: async () => {
            await provider.awaitRequest(0);
            await provider.release(0, {
              frames: providerFixture.toolCallFrames([
                {
                  id: "call-dyn-1",
                  name: "mcp__dyn__c08_echo",
                  arguments: { text: "C08_07_DYNAMIC_OK" },
                },
              ]),
            });
            await provider.awaitRequest(1);
            await provider.release(1, {
              frames: providerFixture.completionFrames(["dyn-done"]),
            });
          },
        },
        eventStep({ type: "agent_settled", aborted: false }),
      ],
    };
  }

  if (cell.variantId === "configured-precedence") {
    return {
      arguments: args,
      rpcSteps: [
        responseStep({
          type: "prompt",
          id: commandId(cell.variantId, "prompt"),
          message: "Invoke shared MCP tool.",
        }),
        {
          control: async () => {
            await provider.awaitRequest(0);
            await provider.release(0, {
              frames: providerFixture.toolCallFrames([
                {
                  id: "call-shared-1",
                  name: "mcp__shared__c08_echo",
                  arguments: { text: "C08_07_SHARED_OK" },
                },
              ]),
            });
            await provider.awaitRequest(1);
            await provider.release(1, {
              frames: providerFixture.completionFrames(["shared-done"]),
            });
          },
        },
        eventStep({ type: "agent_settled", aborted: false }),
      ],
    };
  }

  if (cell.variantId === "scope-isolation") {
    return {
      arguments: args,
      rpcSteps: [
        responseStep({
          type: "prompt",
          id: commandId(cell.variantId, "add"),
          message: "/c08_add_dyn",
        }),
        responseStep({
          type: "prompt",
          id: commandId(cell.variantId, "turn-before"),
          message: "Inspect tools before new_session.",
        }),
        {
          control: async () => {
            await provider.awaitRequest(0);
            await provider.release(0, {
              frames: providerFixture.completionFrames(["before-new-session"]),
            });
          },
        },
        eventStep({ type: "agent_settled", aborted: false }),
        responseStep({
          type: "new_session",
          id: commandId(cell.variantId, "new-session"),
        }),
        responseStep({
          type: "prompt",
          id: commandId(cell.variantId, "turn-after"),
          message: "Inspect tools after new_session.",
        }),
        {
          control: async () => {
            await provider.awaitRequest(1);
            await provider.release(1, {
              frames: providerFixture.completionFrames(["after-new-session"]),
            });
          },
        },
        eventStep({ type: "agent_settled", aborted: false }),
      ],
    };
  }

  // observer-retirement
  return {
    arguments: args,
    rpcSteps: [
      responseStep({
        type: "prompt",
        id: commandId(cell.variantId, "turn-1"),
        message: "Inspect tools before unregister.",
      }),
      {
        control: async () => {
          await provider.awaitRequest(0);
          await provider.release(0, {
            frames: providerFixture.completionFrames(["before-unregister"]),
          });
        },
      },
      eventStep({ type: "agent_settled", aborted: false }),
      responseStep({
        type: "prompt",
        id: commandId(cell.variantId, "remove"),
        message: "/c08_remove_dyn",
      }),
      responseStep({
        type: "prompt",
        id: commandId(cell.variantId, "turn-2"),
        message: "Inspect tools after unregister.",
      }),
      {
        control: async () => {
          await provider.awaitRequest(1);
          await provider.release(1, {
            frames: providerFixture.completionFrames(["after-unregister"]),
          });
        },
      },
      eventStep({ type: "agent_settled", aborted: false }),
    ],
  };
}

export async function projectDynamicMcp(result) {
  const records = outputRecords(result.stdout);
  const variant = findVariant(records);
  const key = variant === null ? null : evidenceKey(result.endpoint, variant);
  const evidence = key === null ? undefined : runEvidence.get(key);
  if (key !== null) runEvidence.delete(key);

  const history = evidence ? evidence.provider.history() : [];
  const tools0 = history[0] ? extractToolNames(history[0].body) : [];
  const tools1 = history[1] ? extractToolNames(history[1].body) : [];
  const toolResultText = history[1] ? extractToolResultsText(history[1].body) : "";

  let diskMcpJsonCreated = false;
  if (evidence?.mcpJsonPath) {
    try {
      await access(evidence.mcpJsonPath);
      diskMcpJsonCreated = true;
    } catch {
      diskMcpJsonCreated = false;
    }
  }

  return {
    succeeded: result.outcome?.status === "exited" && result.outcome?.exitCode === 0,
    dynamicToolDeclared: tools0.includes("mcp__dyn__c08_echo"),
    dynamicToolInvokedOk: toolResultText.includes("C08_07_DYNAMIC_OK"),
    diskMcpJsonCreated,
    diskServerWon: evidence?.diskServer ? evidence.diskServer.toolCalls().length === 1 : false,
    extServerCalls: evidence ? evidence.extServer.toolCalls().length : -1,
    lateToolDeclaredBeforeNewSession: tools0.includes("mcp__late__c08_echo"),
    lateToolAbsentAfterNewSession: !tools1.includes("mcp__late__c08_echo"),
    dynamicToolDeclaredBeforeUnregister: tools0.includes("mcp__dyn__c08_echo"),
    dynamicToolAbsentAfterUnregister: !tools1.includes("mcp__dyn__c08_echo"),
    openStreamsAtExit: evidence ? evidence.extServer.openStreams() : -1,
  };
}

export const C08_07 = {
  id: "C08-07",
  createScenario({ cell }) {
    if (!VARIANTS.has(cell.variantId)) {
      throw new Error(`Unsupported C08-07 variant ${cell.variantId}`);
    }
    return {
      id: `C08-07-${cell.variantId}`,
      cell,
      mode: "rpc",
      modulePath: fileURLToPath(import.meta.url),
      prepareExport: "prepareDynamicMcp",
      projectorExport: "projectDynamicMcp",
      arguments: [],
    };
  },
};
