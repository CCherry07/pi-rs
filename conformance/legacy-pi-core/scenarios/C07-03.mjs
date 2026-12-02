import { StringDecoder } from "node:string_decoder";
import { fileURLToPath } from "node:url";

const VARIANTS = new Set([
  "node-hosted-ui-dialog",
  "node-hosted-ui-widget",
]);

const runEvidence = new Map();

function evidenceKey(endpoint, variant) {
  return `${endpoint}\0${variant}`;
}

function commandId(variant, operation) {
  return `c07-03:${variant}:${operation}`;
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
  if (
    typeof supplied?.ExtensionControlServer?.start === "function" &&
    supplied?.EXTENSION_FIXTURES?.ui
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
    if (record?.type === "response" && typeof record.id === "string" && record.id.startsWith("c07-03:")) {
      const [, variant] = record.id.split(":");
      if (VARIANTS.has(variant)) {
        return variant;
      }
    }
  }
  return null;
}

function attachDialogResponder(child) {
  const decoder = new StringDecoder("utf8");
  let buffered = "";
  const responded = new Set();
  const onData = (chunk) => {
    buffered += decoder.write(chunk);
    while (true) {
      const nl = buffered.indexOf("\n");
      if (nl < 0) break;
      const line = buffered.slice(0, nl).trim();
      buffered = buffered.slice(nl + 1);
      if (!line) continue;
      let record;
      try {
        record = JSON.parse(line);
      } catch {
        continue;
      }
      if (record?.type !== "extension_ui_request" || typeof record.id !== "string") {
        continue;
      }
      if (responded.has(record.id)) continue;
      let reply = null;
      if (record.method === "confirm") {
        reply = { type: "extension_ui_response", id: record.id, confirmed: true };
      } else if (record.method === "select") {
        reply = { type: "extension_ui_response", id: record.id, value: "beta" };
      } else if (record.method === "input") {
        reply = { type: "extension_ui_response", id: record.id, value: "typed-c07" };
      }
      if (reply && child.stdin && !child.stdin.destroyed) {
        responded.add(record.id);
        child.stdin.write(`${JSON.stringify(reply)}\n`);
      }
    }
  };
  child.stdout.on("data", onData);
  child.once("close", () => child.stdout.off("data", onData));
}

export async function prepareExtensionUi({ sandbox, registry, cell, fixtures }) {
  if (!VARIANTS.has(cell.variantId)) {
    throw new Error(`Unsupported C07-03 variant ${cell.variantId}`);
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

  const args = [
    "--no-session",
    "--no-approve",
    "--no-extensions",
    "--no-mcp",
    "-e",
    extFixture.EXTENSION_FIXTURES.ui,
  ];
  if (cell.endpoint === "legacy-node") {
    args.push("--agent-dir", sandbox.agentDir);
  }

  const environment = {
    PI_CONFORMANCE_CONTROL_URL: control.baseUrl,
    PI_C07_GEN_TAG: `c07-03-${cell.variantId}`,
  };

  runEvidence.set(evidenceKey(cell.endpoint, cell.variantId), { control });

  if (cell.variantId === "node-hosted-ui-dialog") {
    return {
      arguments: args,
      environment,
      rpcSteps: [
        {
          control: async (child) => {
            attachDialogResponder(child);
          },
        },
        responseStep({
          type: "prompt",
          id: commandId(cell.variantId, "dialog"),
          message: "/c07_dialog",
        }),
      ],
    };
  }

  return {
    arguments: args,
    environment,
    rpcSteps: [
      responseStep({
        type: "prompt",
        id: commandId(cell.variantId, "widget"),
        message: "/c07_widget",
      }),
    ],
  };
}

export async function projectExtensionUi(result) {
  const records = outputRecords(result.stdout);
  const variant = findVariant(records);
  const key = variant === null ? null : evidenceKey(result.endpoint, variant);
  const evidence = key === null ? undefined : runEvidence.get(key);
  if (key !== null) {
    runEvidence.delete(key);
  }

  const uiRequests = records.filter((rec) => rec?.type === "extension_ui_request");
  const dialogMethods = uiRequests
    .filter((rec) => rec.method === "confirm" || rec.method === "select" || rec.method === "input")
    .map((rec) => rec.method);
  const widgetReq = uiRequests.find(
    (rec) => rec.method === "setWidget" && rec.widgetKey === "c07-widget",
  );
  const notifyReq = uiRequests.find(
    (rec) => rec.method === "notify" && rec.message === "C07_WIDGET_READY",
  );
  const controlEvents = evidence ? evidence.control.events : [];
  const dialogEvent = controlEvents.find(
    (e) => e.callback === "c07_dialog" && e.phase === "completed",
  );

  return {
    succeeded: result.outcome?.status === "exited" && result.outcome?.exitCode === 0,
    dialogMethods,
    dialogResults: dialogEvent?.payload ?? null,
    widgetSet: widgetReq !== undefined,
    widgetLines: Array.isArray(widgetReq?.widgetLines) ? widgetReq.widgetLines : [],
    notifyEmitted: notifyReq !== undefined,
  };
}

export const C07_03 = {
  id: "C07-03",
  createScenario({ cell }) {
    if (!VARIANTS.has(cell.variantId)) {
      throw new Error(`Unsupported C07-03 variant ${cell.variantId}`);
    }
    return {
      id: `C07-03-${cell.variantId}`,
      cell,
      mode: "rpc",
      modulePath: fileURLToPath(import.meta.url),
      prepareExport: "prepareExtensionUi",
      projectorExport: "projectExtensionUi",
      arguments: [],
    };
  },
};
