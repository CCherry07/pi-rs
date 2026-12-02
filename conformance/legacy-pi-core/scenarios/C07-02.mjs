import { readFile } from "node:fs/promises";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

const VARIANTS = new Set([
  "input-patch",
  "tool-result-patch",
  "custom-entry",
  "custom-message",
  "provider-registration",
]);

const runEvidence = new Map();

function evidenceKey(endpoint, variant) {
  return `${endpoint}\0${variant}`;
}

function commandId(variant, operation) {
  return `c07-02:${variant}:${operation}`;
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
    supplied?.EXTENSION_FIXTURES?.patches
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

function findVariant(records) {
  for (const record of records) {
    if (record?.type === "response" && typeof record.id === "string" && record.id.startsWith("c07-02:")) {
      const [, variant] = record.id.split(":");
      if (VARIANTS.has(variant)) {
        return variant;
      }
    }
  }
  return null;
}

function extractMessagesText(body, roles) {
  if (!body || !Array.isArray(body.messages)) return "";
  return body.messages
    .filter((msg) => roles.includes(msg?.role))
    .map((msg) => {
      if (typeof msg.content === "string") return msg.content;
      if (Array.isArray(msg.content)) {
        return msg.content.map((p) => (typeof p?.text === "string" ? p.text : "")).join("");
      }
      return "";
    })
    .join("\n");
}

export async function prepareExtensionPatchesProvider({ sandbox, registry, cell, fixtures }) {
  if (!VARIANTS.has(cell.variantId)) {
    throw new Error(`Unsupported C07-02 variant ${cell.variantId}`);
  }
  const providerFixture = await scriptedProvider(fixtures);
  const catalog = await catalogFixture(fixtures);
  const extFixture = await extensionFixture(fixtures);
  const provider = await providerFixture.ScriptedTurnServer.start();
  registry.registerCloseable(provider);
  const control = await extFixture.ExtensionControlServer.start();
  registry.registerCloseable(control);

  const sessionPath = join(sandbox.cwd, `c07-02-${cell.variantId}.jsonl`);
  const args = ["--no-approve", "--no-extensions", "--no-mcp"];
  if (cell.endpoint === "legacy-node") {
    args.push("--agent-dir", sandbox.agentDir);
  }

  const environment = {
    PI_CONFORMANCE_CONTROL_URL: control.baseUrl,
    PI_C07_GEN_TAG: `c07-02-${cell.variantId}`,
  };

  if (cell.variantId !== "provider-registration") {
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
  }

  runEvidence.set(evidenceKey(cell.endpoint, cell.variantId), {
    provider,
    control,
    sessionPath,
  });

  if (cell.variantId === "input-patch") {
    args.push("--no-session", "-e", extFixture.EXTENSION_FIXTURES.patches);
    return {
      arguments: args,
      environment,
      rpcSteps: [
        responseStep({
          type: "prompt",
          id: commandId(cell.variantId, "prompt"),
          message: "Hello PATCH_ME world",
        }),
        {
          control: async () => {
            await provider.awaitRequest(0);
            await provider.release(0, {
              frames: providerFixture.completionFrames(["input-patched-ok"]),
            });
          },
        },
        eventStep({ type: "agent_settled", aborted: false }),
      ],
    };
  }

  if (cell.variantId === "tool-result-patch") {
    args.push(
      "--no-session",
      "-e",
      extFixture.EXTENSION_FIXTURES.basic,
      "-e",
      extFixture.EXTENSION_FIXTURES.patches,
    );
    return {
      arguments: args,
      environment,
      rpcSteps: [
        responseStep({
          type: "prompt",
          id: commandId(cell.variantId, "prompt"),
          message: "Invoke echo tool for patching.",
        }),
        {
          control: async () => {
            await provider.awaitRequest(0);
            await provider.release(0, {
              frames: providerFixture.toolCallFrames([
                {
                  id: "call-patch-1",
                  name: "c07_echo_tool",
                  arguments: { message: "patch-me" },
                },
              ]),
            });
            await provider.awaitRequest(1);
            await provider.release(1, {
              frames: providerFixture.completionFrames(["tool-result-patched-ok"]),
            });
          },
        },
        eventStep({ type: "agent_settled", aborted: false }),
      ],
    };
  }

  if (cell.variantId === "custom-entry" || cell.variantId === "custom-message") {
    args.push("--session", sessionPath, "-e", extFixture.EXTENSION_FIXTURES.patches);
    const mode = cell.variantId === "custom-entry" ? "entry" : "message";
    return {
      arguments: args,
      environment,
      rpcSteps: [
        responseStep({
          type: "prompt",
          id: commandId(cell.variantId, "record"),
          message: `/c07_record_custom ${mode}`,
        }),
        responseStep({
          type: "prompt",
          id: commandId(cell.variantId, "materialize"),
          message: `Materialize ${cell.variantId}.`,
        }),
        {
          control: async () => {
            await provider.awaitRequest(0);
            await provider.release(0, {
              frames: providerFixture.completionFrames([`${cell.variantId}-ok`]),
            });
          },
        },
        eventStep({ type: "agent_settled", aborted: false }),
      ],
    };
  }

  // provider-registration
  args.push(
    "--no-session",
    "-e",
    extFixture.EXTENSION_FIXTURES.provider,
    "--provider",
    "c07-ext-provider",
    "--model",
    "c07-ext-model",
  );
  environment.PI_C07_PROVIDER_URL = provider.baseUrl;
  return {
    arguments: args,
    environment,
    rpcSteps: [
      responseStep({
        type: "prompt",
        id: commandId(cell.variantId, "prompt"),
        message: "Route via extension provider.",
      }),
      {
        control: async () => {
          await provider.awaitRequest(0);
          await provider.release(0, {
            frames: providerFixture.completionFrames(["ext-provider-ok"]),
          });
        },
      },
      eventStep({ type: "agent_settled", aborted: false }),
    ],
  };
}

export async function projectExtensionPatchesProvider(result) {
  const records = outputRecords(result.stdout);
  const variant = findVariant(records);
  const key = variant === null ? null : evidenceKey(result.endpoint, variant);
  const evidence = key === null ? undefined : runEvidence.get(key);
  if (key !== null) {
    runEvidence.delete(key);
  }

  const history = evidence ? evidence.provider.history() : [];
  const controlEvents = evidence ? evidence.control.events : [];
  const firstUserText = history[0] ? extractMessagesText(history[0].body, ["user"]) : "";
  const secondToolText = history[1] ? extractMessagesText(history[1].body, ["tool"]) : "";

  let sessionRaw = "";
  if (evidence?.sessionPath) {
    try {
      sessionRaw = await readFile(evidence.sessionPath, "utf8");
    } catch {
      sessionRaw = "";
    }
  }

  const firstHeaders = history[0]?.headers ?? {};
  const authHeader = String(firstHeaders.authorization ?? firstHeaders.Authorization ?? "");

  return {
    succeeded: result.outcome?.status === "exited" && result.outcome?.exitCode === 0,
    requestCount: history.length,
    inputPatchedInRequest: firstUserText.includes("Hello PATCHED_INPUT_MARKER world"),
    rawInputAbsentFromRequest: !firstUserText.includes("PATCH_ME"),
    beforeProviderRequestObserved: controlEvents.some(
      (e) => e.callback === "before_provider_request" && e.phase === "observe",
    ),
    toolResultPatchedInRequest:
      secondToolText.includes("C07_ECHO:patch-me") &&
      secondToolText.includes("PATCHED_TOOL_RESULT_MARKER"),
    customEntryPersisted:
      sessionRaw.includes("c07-custom-entry") &&
      sessionRaw.includes("C07_CUSTOM_ENTRY_VALUE"),
    customMessageDeliveredToProvider: firstUserText.includes("C07_CUSTOM_MESSAGE_CONTENT"),
    customMessagePersisted:
      sessionRaw.includes("c07-custom-msg") &&
      sessionRaw.includes("C07_CUSTOM_MESSAGE_CONTENT"),
    registeredProviderRouted: history.length === 1,
    registeredProviderModel: history[0]?.body?.model ?? null,
    registeredProviderAuthMatched: authHeader === "Bearer c07-ext-key",
  };
}

export const C07_02 = {
  id: "C07-02",
  createScenario({ cell }) {
    if (!VARIANTS.has(cell.variantId)) {
      throw new Error(`Unsupported C07-02 variant ${cell.variantId}`);
    }
    return {
      id: `C07-02-${cell.variantId}`,
      cell,
      mode: "rpc",
      modulePath: fileURLToPath(import.meta.url),
      prepareExport: "prepareExtensionPatchesProvider",
      projectorExport: "projectExtensionPatchesProvider",
      arguments: [],
    };
  },
};
