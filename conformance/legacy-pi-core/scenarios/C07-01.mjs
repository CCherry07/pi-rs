import { fileURLToPath } from "node:url";

const NODE_VARIANTS = new Set([
  "extension-load",
  "tool-hook",
  "command-hook",
  "agent-hook",
  "session-hook",
]);

const STANDALONE_VARIANTS = new Set([
  "standalone-native-operation",
  "standalone-js-rejection",
]);

const ALL_VARIANTS = new Set([...NODE_VARIANTS, ...STANDALONE_VARIANTS]);
const runEvidence = new Map();

function evidenceKey(endpoint, variant) {
  return `${endpoint}\0${variant}`;
}

function commandId(variant, operation) {
  return `c07-01:${variant}:${operation}`;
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

async function extensionFixture(fixtures) {
  const supplied = fixtures?.["javascript-extensions"];
  if (
    typeof supplied?.ExtensionControlServer?.start === "function" &&
    supplied?.EXTENSION_FIXTURES?.basic
  ) {
    return supplied;
  }
  return import(new URL("../fixtures/javascript-extensions.mjs", import.meta.url));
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

function findVariant(result, records) {
  for (const record of records) {
    if (record?.type === "response" && typeof record.id === "string" && record.id.startsWith("c07-01:")) {
      const [, variant] = record.id.split(":");
      if (ALL_VARIANTS.has(variant)) {
        return variant;
      }
    }
  }
  const stdout = String(result?.stdout ?? "");
  if (stdout.includes("Standalone native ok.")) {
    return "standalone-native-operation";
  }
  const stderr = String(result?.stderr ?? "");
  if (stderr.includes("JavaScript/TypeScript extensions") || stderr.includes("@pi-rs/cli")) {
    return "standalone-js-rejection";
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

export async function prepareExtensionLoadHooks({ sandbox, registry, cell, fixtures }) {
  if (!ALL_VARIANTS.has(cell.variantId)) {
    throw new Error(`Unsupported C07-01 variant ${cell.variantId}`);
  }
  const providerFixture = await scriptedProvider(fixtures);
  const catalog = await catalogFixture(fixtures);
  const extFixture = await extensionFixture(fixtures);
  const provider = await providerFixture.ScriptedTurnServer.start();
  registry.registerCloseable(provider);
  const control = await extFixture.ExtensionControlServer.start();
  registry.registerCloseable(control);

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

  runEvidence.set(evidenceKey(cell.endpoint, cell.variantId), { provider, control });

  if (STANDALONE_VARIANTS.has(cell.variantId)) {
    const args = ["--no-session", "--no-approve", "--no-mcp"];
    if (cell.variantId === "standalone-native-operation") {
      args.push("--no-extensions", "Confirm standalone native operation.");
      provider.awaitRequest(0).then(
        () => provider.release(0, {
          frames: providerFixture.completionFrames(["Standalone native ok."]),
        }),
        () => {},
      );
    } else {
      args.push("--no-extensions", "-e", extFixture.EXTENSION_FIXTURES.basic, "Should reject JS.");
    }
    return { arguments: args };
  }

  const args = [
    "--no-session",
    "--no-approve",
    "--no-extensions",
    "--no-mcp",
    "-e",
    extFixture.EXTENSION_FIXTURES.basic,
  ];
  if (cell.endpoint === "legacy-node") {
    args.push("--agent-dir", sandbox.agentDir);
  }

  const environment = {
    PI_CONFORMANCE_CONTROL_URL: control.baseUrl,
    PI_C07_GEN_TAG: `c07-01-${cell.variantId}`,
  };

  if (cell.variantId === "extension-load") {
    return {
      arguments: args,
      environment,
      rpcSteps: [
        responseStep({ type: "get_commands", id: commandId(cell.variantId, "commands") }),
        responseStep({
          type: "prompt",
          id: commandId(cell.variantId, "prompt"),
          message: "Verify extension load.",
        }),
        {
          control: async () => {
            await provider.awaitRequest(0);
            await provider.release(0, {
              frames: providerFixture.completionFrames(["ext-loaded"]),
            });
          },
        },
        eventStep({ type: "agent_settled", aborted: false }),
      ],
    };
  }

  if (cell.variantId === "tool-hook") {
    return {
      arguments: args,
      environment,
      rpcSteps: [
        responseStep({
          type: "prompt",
          id: commandId(cell.variantId, "prompt"),
          message: "Call c07_echo_tool.",
        }),
        {
          control: async () => {
            await provider.awaitRequest(0);
            await provider.release(0, {
              frames: providerFixture.toolCallFrames([
                {
                  id: "call-c07-1",
                  name: "c07_echo_tool",
                  arguments: { message: "hello-c07" },
                },
              ]),
            });
            await provider.awaitRequest(1);
            await provider.release(1, {
              frames: providerFixture.completionFrames(["tool-hook-done"]),
            });
          },
        },
        eventStep({ type: "agent_settled", aborted: false }),
      ],
    };
  }

  if (cell.variantId === "command-hook") {
    return {
      arguments: args,
      environment,
      rpcSteps: [
        responseStep({
          type: "prompt",
          id: commandId(cell.variantId, "cmd"),
          message: "/c07_cmd hello-arg",
        }),
      ],
    };
  }

  // agent-hook and session-hook
  return {
    arguments: args,
    environment,
    rpcSteps: [
      responseStep({
        type: "prompt",
        id: commandId(cell.variantId, "prompt"),
        message: `Run hooks for ${cell.variantId}.`,
      }),
      {
        control: async () => {
          await provider.awaitRequest(0);
          await provider.release(0, {
            frames: providerFixture.completionFrames([`${cell.variantId}-done`]),
          });
        },
      },
      eventStep({ type: "agent_settled", aborted: false }),
    ],
  };
}

export async function projectExtensionLoadHooks(result) {
  const records = outputRecords(result.stdout);
  const variant = findVariant(result, records);
  const key = variant === null ? null : evidenceKey(result.endpoint, variant);
  const evidence = key === null ? undefined : runEvidence.get(key);
  if (key !== null) {
    runEvidence.delete(key);
  }

  const history = evidence ? evidence.provider.history() : [];
  const controlEvents = evidence ? evidence.control.events : [];
  const commandsResp = variant === null
    ? undefined
    : records.find(
        (rec) => rec?.type === "response" && rec.id === commandId(variant, "commands"),
      );
  const commands = Array.isArray(commandsResp?.data?.commands)
    ? commandsResp.data.commands
    : [];
  const commandNames = commands.map((cmd) => cmd?.name).filter((name) => typeof name === "string");

  const toolNames = history[0] ? extractToolNames(history[0].body) : [];
  const secondTurnToolResults = history[1] ? extractToolResultsText(history[1].body) : "";
  const callbackOrder = controlEvents.map((e) => e.callback);
  const agentHookOrder = callbackOrder.filter((name) =>
    name === "before_agent_start" || name === "agent_start" || name === "agent_end"
  );
  const sessionStartIndex = callbackOrder.indexOf("session_start");
  const firstAgentIndex = callbackOrder.findIndex(
    (name) => name === "before_agent_start" || name === "agent_start",
  );
  const stderr = String(result.stderr ?? "");

  return {
    succeeded: result.outcome?.status === "exited" && result.outcome?.exitCode === 0,
    requestCount: history.length,
    hasExtensionCommand: commandNames.includes("c07_cmd"),
    hasExtensionToolInRequest: toolNames.includes("c07_echo_tool"),
    toolExecuted: controlEvents.some(
      (e) => e.callback === "c07_echo_tool" && e.phase === "execute" && e.payload?.text === "C07_ECHO:hello-c07",
    ),
    toolResultSentToProvider: secondTurnToolResults.includes("C07_ECHO:hello-c07"),
    commandExecutedWithArg: controlEvents.some(
      (e) => e.callback === "c07_cmd" && e.phase === "execute" && e.payload?.args === "hello-arg",
    ),
    agentHookOrder,
    sessionStartFired: sessionStartIndex >= 0,
    sessionShutdownFired: callbackOrder.includes("session_shutdown"),
    sessionStartBeforeAgent: sessionStartIndex >= 0 && firstAgentIndex > sessionStartIndex,
    mentionsNodeHostGuidance: stderr.includes("@pi-rs/cli") && stderr.includes("--no-extensions"),
  };
}

export const C07_01 = {
  id: "C07-01",
  createScenario({ cell }) {
    if (!ALL_VARIANTS.has(cell.variantId)) {
      throw new Error(`Unsupported C07-01 variant ${cell.variantId}`);
    }
    return {
      id: `C07-01-${cell.variantId}`,
      cell,
      mode: STANDALONE_VARIANTS.has(cell.variantId) ? "print" : "rpc",
      modulePath: fileURLToPath(import.meta.url),
      prepareExport: "prepareExtensionLoadHooks",
      projectorExport: "projectExtensionLoadHooks",
      arguments: [],
    };
  },
};
