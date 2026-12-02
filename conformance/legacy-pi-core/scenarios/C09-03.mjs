import { StringDecoder } from "node:string_decoder";
import { fileURLToPath } from "node:url";

import {
  extractAssistantTextFromRecords,
  parseNdjsonLines,
} from "../drivers/frontend.mjs";

const VARIANTS = new Set([
  "rpc-command",
  "rpc-correlation",
  "rpc-queue",
  "rpc-dialog",
  "rpc-cancel",
  "rpc-eof",
  "rpc-signal",
  "rpc-backpressure",
]);

const runEvidence = new Map();

function evidenceKey(endpoint, variant) {
  return `${endpoint}\0${variant}`;
}

function commandId(variant, operation) {
  return `c09-03:${variant}:${operation}`;
}

function responseStep(command, success = true) {
  return {
    send: command,
    waitFor: {
      type: "response",
      id: command.id,
      success,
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

function findVariant(records) {
  for (const record of records) {
    if (record?.type === "response" && typeof record.id === "string" && record.id.startsWith("c09-03:")) {
      const [, variant] = record.id.split(":");
      if (VARIANTS.has(variant)) return variant;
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
      if (record?.type !== "extension_ui_request" || typeof record.id !== "string") continue;
      if (responded.has(record.id)) continue;
      let reply = null;
      if (record.method === "confirm") {
        reply = { type: "extension_ui_response", id: record.id, confirmed: true };
      } else if (record.method === "select") {
        reply = { type: "extension_ui_response", id: record.id, value: "alpha" };
      } else if (record.method === "input") {
        reply = { type: "extension_ui_response", id: record.id, value: "rpc-dialog-ok" };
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

function extractUserMessagesText(body) {
  if (!body || !Array.isArray(body.messages)) return "";
  return body.messages
    .filter((m) => m?.role === "user")
    .map((m) =>
      typeof m.content === "string"
        ? m.content
        : Array.isArray(m.content)
          ? m.content.map((p) => (typeof p?.text === "string" ? p.text : "")).join("")
          : "",
    )
    .join("\n");
}

export async function prepareRpcFrontend({ sandbox, registry, cell, fixtures }) {
  if (!VARIANTS.has(cell.variantId)) {
    throw new Error(`Unsupported C09-03 variant ${cell.variantId}`);
  }
  const providerFixture = await scriptedProvider(fixtures);
  const catalog = await catalogFixture(fixtures);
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

  const args = ["--no-session", "--no-approve", "--no-extensions", "--no-mcp"];
  if (cell.endpoint === "legacy-node") {
    args.push("--agent-dir", sandbox.agentDir);
  }

  let control = null;
  let environment = {};

  if (cell.variantId === "rpc-dialog") {
    const ext = await extensionFixture(fixtures);
    control = await ext.ExtensionControlServer.start();
    registry.registerCloseable(control);
    args.push("-e", ext.EXTENSION_FIXTURES.ui);
    environment = { PI_CONFORMANCE_CONTROL_URL: control.baseUrl };
  }

  runEvidence.set(evidenceKey(cell.endpoint, cell.variantId), { provider, control });

  if (cell.variantId === "rpc-command") {
    return {
      arguments: args,
      rpcSteps: [
        responseStep({ type: "get_state", id: commandId(cell.variantId, "state") }, true),
        responseStep({ type: "unknown_c09_cmd", id: commandId(cell.variantId, "unknown") }, false),
        responseStep({ type: "get_commands", id: commandId(cell.variantId, "commands") }, true),
      ],
    };
  }

  if (cell.variantId === "rpc-correlation") {
    return {
      arguments: args,
      rpcSteps: [
        responseStep({
          type: "prompt",
          id: commandId(cell.variantId, "prompt"),
          message: "Hold for interleaved correlation.",
        }),
        {
          control: async () => {
            await provider.awaitRequest(0);
          },
        },
        responseStep({ type: "get_state", id: commandId(cell.variantId, "interleaved-state") }, true),
        {
          control: async () => {
            await provider.release(0, {
              frames: providerFixture.completionFrames(["correlated-ok"]),
            });
          },
        },
        eventStep({ type: "agent_settled", aborted: false }),
      ],
    };
  }

  if (cell.variantId === "rpc-queue") {
    return {
      arguments: args,
      rpcSteps: [
        responseStep({
          type: "prompt",
          id: commandId(cell.variantId, "turn-1"),
          message: "Initial turn for queue.",
        }),
        {
          control: async () => {
            await provider.awaitRequest(0);
          },
        },
        responseStep({
          type: "follow_up",
          id: commandId(cell.variantId, "queue-followup"),
          message: "QUEUED_FOLLOW_UP_C09",
        }),
        {
          control: async () => {
            await provider.release(0, {
              frames: providerFixture.completionFrames(["turn-1-done"]),
            });
            await provider.awaitRequest(1);
            await provider.release(1, {
              frames: providerFixture.completionFrames(["turn-2-done"]),
            });
          },
        },
        eventStep({ type: "agent_settled", aborted: false }),
      ],
    };
  }

  if (cell.variantId === "rpc-dialog") {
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

  if (cell.variantId === "rpc-cancel") {
    return {
      arguments: args,
      rpcSteps: [
        responseStep({
          type: "prompt",
          id: commandId(cell.variantId, "prompt"),
          message: "Hold for abort.",
        }),
        {
          control: async () => {
            await provider.awaitRequest(0);
          },
        },
        responseStep({ type: "abort", id: commandId(cell.variantId, "abort") }, true),
        eventStep({ type: "agent_settled", aborted: true }),
      ],
    };
  }

  if (cell.variantId === "rpc-eof" || cell.variantId === "rpc-signal") {
    return {
      arguments: args,
      timeoutMs: 15_000,
      rpcSteps: [
        responseStep({
          type: "prompt",
          id: commandId(cell.variantId, "prompt"),
          message: `Hold for ${cell.variantId}.`,
        }),
        {
          control: async (child) => {
            await provider.awaitRequest(0);
            if (cell.variantId === "rpc-eof") {
              if (child.stdin && !child.stdin.destroyed) {
                child.stdin.end();
              }
            } else {
              child.kill("SIGTERM");
            }
          },
        },
      ],
    };
  }

  // rpc-backpressure: pause stdout briefly while 64 chunks stream, then resume.
  const chunks = Array.from({ length: 64 }, (_, i) => `[bp-${i}]`);
  return {
    arguments: args,
    rpcSteps: [
      responseStep({
        type: "prompt",
        id: commandId(cell.variantId, "prompt"),
        message: "Stream backpressure chunks.",
      }),
      {
        control: async (child) => {
          await provider.awaitRequest(0);
          child.stdout.pause();
          await provider.release(0, {
            frames: providerFixture.completionFrames(chunks),
          });
          await new Promise((resolve) => setTimeout(resolve, 40));
          child.stdout.resume();
        },
      },
      eventStep({ type: "agent_settled", aborted: false }),
    ],
  };
}

export async function projectRpcFrontend(result) {
  const { records, allLinesValidJson } = parseNdjsonLines(result.stdout);
  const variant = findVariant(records);
  const key = variant === null ? null : evidenceKey(result.endpoint, variant);
  const evidence = key === null ? undefined : runEvidence.get(key);
  if (key !== null) runEvidence.delete(key);

  const outcome = result.outcome ?? {};
  const history = evidence ? evidence.provider.history() : [];
  const controlEvents = evidence?.control ? evidence.control.events : [];
  const secondUsers = history[1] ? extractUserMessagesText(history[1].body) : "";
  const assistantText = extractAssistantTextFromRecords(records);

  const byId = (op) =>
    variant === null
      ? undefined
      : records.find((r) => r?.type === "response" && r.id === commandId(variant, op));

  return {
    succeeded: outcome.status === "exited" && outcome.exitCode === 0,
    timedOut: outcome.status === "timed-out",
    terminatedCleanly:
      outcome.status === "exited" ||
      (outcome.status === "signaled" && (outcome.signal === "SIGTERM" || outcome.signal === "SIGINT")),
    allLinesValidJson,
    stateSucceeded: byId("state")?.success === true,
    unknownCommandRejected: byId("unknown")?.success === false,
    interleavedStateCorrelated: byId("interleaved-state")?.success === true,
    followUpDeliveredToProvider: secondUsers.includes("QUEUED_FOLLOW_UP_C09"),
    dialogRoundTripOk: controlEvents.some(
      (e) =>
        e.callback === "c07_dialog" &&
        e.phase === "completed" &&
        e.payload?.confirmed === true &&
        e.payload?.selected === "alpha" &&
        e.payload?.entered === "rpc-dialog-ok",
    ),
    abortedSettled: records.some((r) => r?.type === "agent_settled" && r.aborted === true),
    backpressureStreamComplete:
      assistantText.includes("[bp-0]") && assistantText.includes("[bp-63]"),
  };
}

export const C09_03 = {
  id: "C09-03",
  createScenario({ cell }) {
    if (!VARIANTS.has(cell.variantId)) {
      throw new Error(`Unsupported C09-03 variant ${cell.variantId}`);
    }
    return {
      id: `C09-03-${cell.variantId}`,
      cell,
      mode: "rpc",
      modulePath: fileURLToPath(import.meta.url),
      prepareExport: "prepareRpcFrontend",
      projectorExport: "projectRpcFrontend",
      arguments: [],
    };
  },
};
