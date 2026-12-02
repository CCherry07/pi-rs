import { writeFile } from "node:fs/promises";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

const VARIANTS = new Set([
  "reload-success",
  "reload-rollback",
  "stale-context-retirement",
]);

const runEvidence = new Map();

function evidenceKey(endpoint, variant) {
  return `${endpoint}\0${variant}`;
}

function commandId(variant, operation) {
  return `c07-04:${variant}:${operation}`;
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

async function scriptedProvider(fixtures) {
  const supplied = fixtures?.["provider-script"];
  if (typeof supplied?.ScriptedTurnServer?.start === "function") {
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
  if (typeof supplied?.ExtensionControlServer?.start === "function") {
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
    if (record?.type === "response" && typeof record.id === "string" && record.id.startsWith("c07-04:")) {
      const [, variant] = record.id.split(":");
      if (VARIANTS.has(variant)) {
        return variant;
      }
    }
  }
  return null;
}

function buildReloadExtensionSource(version, { extraCommand = false, saveStale = false, checkStale = false } = {}) {
  return `
async function emit(callback, phase, payload) {
  const url = process.env.PI_CONFORMANCE_CONTROL_URL;
  if (!url) return;
  try {
    await fetch(url + "/event", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ generation: ${JSON.stringify(version)}, callback, phase, payload: payload ?? null }),
    });
  } catch {}
}

export default function (pi) {
  pi.registerCommand("c07_version_cmd", {
    description: "Report active extension generation version.",
    async handler() {
      await emit("c07_version_cmd", "execute", { version: ${JSON.stringify(version)} });
      ${checkStale ? `
      let staleRejected = false;
      let staleError = null;
      const staleCtx = globalThis.__c07StaleCtx;
      if (staleCtx) {
        try {
          staleCtx.sessionManager.getLeafId();
          staleCtx.getSystemPrompt();
          await staleCtx.sendMessage({ customType: "c07-stale", content: "stale", display: false });
        } catch (err) {
          staleRejected = true;
          staleError = err instanceof Error ? err.message : String(err);
        }
      }
      await emit("c07_stale_check", "checked", { hasStaleCtx: Boolean(staleCtx), staleRejected, staleError });
      ` : ""}
    },
  });

  ${extraCommand ? `
  pi.registerCommand("c07_v2_only", {
    description: "Command only present in generation v2.",
    async handler() {
      await emit("c07_v2_only", "execute", { version: ${JSON.stringify(version)} });
    },
  });
  ` : ""}

  pi.registerCommand("c07_trigger_reload", {
    description: "Trigger generation reload.",
    async handler(_args, ctx) {
      ${saveStale ? "globalThis.__c07StaleCtx = ctx;" : ""}
      try {
        await ctx.reload();
        await emit("c07_trigger_reload", "reloaded", { from: ${JSON.stringify(version)} });
      } catch (error) {
        await emit("c07_trigger_reload", "reload_failed", {
          from: ${JSON.stringify(version)},
          error: error instanceof Error ? error.message : String(error),
        });
      }
    },
  });
}
`;
}

function buildBrokenExtensionSource() {
  return `
export default function () {
  throw new Error("C07_INTENTIONAL_BROKEN_RELOAD");
}
`;
}

export async function prepareExtensionReloadRetirement({ sandbox, registry, cell, fixtures }) {
  if (!VARIANTS.has(cell.variantId)) {
    throw new Error(`Unsupported C07-04 variant ${cell.variantId}`);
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

  const extPath = join(sandbox.agentDir, "c07-reload-ext.ts");
  await writeFile(
    extPath,
    buildReloadExtensionSource("v1", {
      saveStale: cell.variantId === "stale-context-retirement",
    }),
    "utf8",
  );

  const args = [
    "--no-session",
    "--no-approve",
    "--no-extensions",
    "--no-mcp",
    "-e",
    extPath,
  ];
  if (cell.endpoint === "legacy-node") {
    args.push("--agent-dir", sandbox.agentDir);
  }

  const environment = {
    PI_CONFORMANCE_CONTROL_URL: control.baseUrl,
  };

  runEvidence.set(evidenceKey(cell.endpoint, cell.variantId), { control });

  if (cell.variantId === "reload-success") {
    return {
      arguments: args,
      environment,
      rpcSteps: [
        responseStep({
          type: "prompt",
          id: commandId(cell.variantId, "ver-before"),
          message: "/c07_version_cmd",
        }),
        {
          control: async () => {
            await writeFile(
              extPath,
              buildReloadExtensionSource("v2", { extraCommand: true }),
              "utf8",
            );
          },
        },
        responseStep({
          type: "prompt",
          id: commandId(cell.variantId, "reload"),
          message: "/c07_trigger_reload",
        }),
        responseStep({
          type: "get_commands",
          id: commandId(cell.variantId, "commands-after"),
        }),
        responseStep({
          type: "prompt",
          id: commandId(cell.variantId, "ver-after"),
          message: "/c07_version_cmd",
        }),
      ],
    };
  }

  if (cell.variantId === "reload-rollback") {
    return {
      arguments: args,
      environment,
      rpcSteps: [
        responseStep({
          type: "prompt",
          id: commandId(cell.variantId, "ver-before"),
          message: "/c07_version_cmd",
        }),
        {
          control: async () => {
            await writeFile(extPath, buildBrokenExtensionSource(), "utf8");
          },
        },
        responseStep({
          type: "prompt",
          id: commandId(cell.variantId, "reload"),
          message: "/c07_trigger_reload",
        }),
        responseStep({
          type: "prompt",
          id: commandId(cell.variantId, "ver-after"),
          message: "/c07_version_cmd",
        }),
      ],
    };
  }

  // stale-context-retirement
  return {
    arguments: args,
    environment,
    rpcSteps: [
      responseStep({
        type: "prompt",
        id: commandId(cell.variantId, "ver-before"),
        message: "/c07_version_cmd",
      }),
      {
        control: async () => {
          await writeFile(
            extPath,
            buildReloadExtensionSource("v2", { extraCommand: true, checkStale: true }),
            "utf8",
          );
        },
      },
      responseStep({
        type: "prompt",
        id: commandId(cell.variantId, "reload-and-stale"),
        message: "/c07_trigger_reload",
      }),
      responseStep({
        type: "prompt",
        id: commandId(cell.variantId, "ver-after"),
        message: "/c07_version_cmd",
      }),
    ],
  };
}

export async function projectExtensionReloadRetirement(result) {
  const records = outputRecords(result.stdout);
  const variant = findVariant(records);
  const key = variant === null ? null : evidenceKey(result.endpoint, variant);
  const evidence = key === null ? undefined : runEvidence.get(key);
  if (key !== null) {
    runEvidence.delete(key);
  }

  const controlEvents = evidence ? evidence.control.events : [];
  const versionsObserved = controlEvents
    .filter((e) => e.callback === "c07_version_cmd" && e.phase === "execute")
    .map((e) => e.payload?.version);
  const commandsAfter = variant === null
    ? undefined
    : records.find(
        (rec) => rec?.type === "response" && rec.id === commandId(variant, "commands-after"),
      );
  const commandNames = Array.isArray(commandsAfter?.data?.commands)
    ? commandsAfter.data.commands.map((c) => c?.name).filter((n) => typeof n === "string")
    : [];

  const staleEvent = controlEvents.find((e) => e.callback === "c07_stale_check");

  return {
    succeeded: result.outcome?.status === "exited" && result.outcome?.exitCode === 0,
    versionsObserved,
    hasV2CommandAfterReload: commandNames.includes("c07_v2_only"),
    reloadCompleted: controlEvents.some(
      (e) => e.callback === "c07_trigger_reload" && e.phase === "reloaded",
    ),
    reloadFailedObserved: controlEvents.some(
      (e) => e.callback === "c07_trigger_reload" && e.phase === "reload_failed",
    ),
    staleContextRejected: staleEvent?.payload?.staleRejected === true,
    gen2ActiveAfterRetirement: versionsObserved.includes("v2"),
  };
}

export const C07_04 = {
  id: "C07-04",
  createScenario({ cell }) {
    if (!VARIANTS.has(cell.variantId)) {
      throw new Error(`Unsupported C07-04 variant ${cell.variantId}`);
    }
    return {
      id: `C07-04-${cell.variantId}`,
      cell,
      mode: "rpc",
      modulePath: fileURLToPath(import.meta.url),
      prepareExport: "prepareExtensionReloadRetirement",
      projectorExport: "projectExtensionReloadRetirement",
      arguments: [],
    };
  },
};
