import { join } from "node:path";

const normalizers = Object.freeze([
  "temp-paths",
  "generated-uuids",
  "timestamps",
]);
const variants = new Set([
  "interrupted-assistant-repair",
  "interrupted-tool-pair-repair",
]);
const runEvidence = new Map();

function evidenceKey(endpoint, variant) {
  return `${endpoint}\0${variant}`;
}

function commandId(variant, operation) {
  return `c04-02:${variant}:${operation}`;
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
    typeof supplied?.configureScriptedProvider === "function" &&
    typeof supplied?.completionFrames === "function" &&
    typeof supplied?.toolCallFrames === "function"
  ) {
    return supplied;
  }
  return import(new URL("../fixtures/provider-script.mjs", import.meta.url));
}

async function sessionHistoryFixture(fixtures) {
  const supplied = fixtures?.["session-history"];
  if (
    typeof supplied?.materializePersistenceHistory === "function" &&
    typeof supplied?.projectSessionDocument === "function"
  ) {
    return supplied;
  }
  return import(new URL("../fixtures/session-history.mjs", import.meta.url));
}

export async function prepareInterruptedRepair({ sandbox, registry, cell, fixtures }) {
  if (!variants.has(cell.variantId)) {
    throw new Error(`Unsupported C04-02 variant ${cell.variantId}`);
  }
  const providerFixture = await scriptedProvider(fixtures);
  const historyFixture = await sessionHistoryFixture(fixtures);
  const provider = await providerFixture.ScriptedTurnServer.start();
  registry.registerCloseable(provider);
  const arguments_ = await providerFixture.configureScriptedProvider({
    sandbox,
    endpoint: cell.endpoint,
    baseUrl: provider.baseUrl,
  });

  const source = join(sandbox.cwd, `${cell.variantId}.jsonl`);
  await historyFixture.materializePersistenceHistory({
    endpoint: cell.endpoint,
    scenarioId: "C04-02",
    variant: cell.variantId,
    cwd: sandbox.cwd,
    path: source,
  });

  const observed = {
    variant: cell.variantId,
    source,
    provider,
    historyFixture,
    documentAtContinuationBarrier: null,
  };
  runEvidence.set(evidenceKey(cell.endpoint, cell.variantId), observed);

  if (cell.variantId === "interrupted-assistant-repair") {
    return {
      arguments: arguments_,
      rpcSteps: [
        responseStep({
          type: "switch_session",
          id: commandId(cell.variantId, "switch"),
          sessionPath: source,
        }),
        responseStep({
          type: "get_entries",
          id: commandId(cell.variantId, "entries-before"),
        }),
        responseStep({
          type: "prompt",
          id: commandId(cell.variantId, "prompt"),
          message: "continue after interruption",
        }),
        {
          control: async () => {
            await provider.awaitRequest(0);
            await provider.release(0, {
              frames: providerFixture.completionFrames(["recovered after interrupt"]),
            });
          },
        },
        eventStep({ type: "agent_settled", aborted: false }),
        responseStep({
          type: "get_state",
          id: commandId(cell.variantId, "state-after"),
        }),
      ],
    };
  }

  return {
    arguments: arguments_,
    rpcSteps: [
      responseStep({
        type: "switch_session",
        id: commandId(cell.variantId, "switch"),
        sessionPath: source,
      }),
      responseStep({
        type: "prompt",
        id: commandId(cell.variantId, "prompt"),
        message: "continue with a live tool call",
      }),
      {
        control: async () => {
          await provider.awaitRequest(0);
          await provider.release(0, {
            frames: providerFixture.toolCallFrames([{
              id: "live-call-1",
              name: "write",
              arguments: { path: "paired.txt", content: "paired-bytes" },
            }]),
          });
        },
      },
      {
        control: async () => {
          await provider.awaitRequest(1);
          observed.documentAtContinuationBarrier = await historyFixture.projectSessionDocument(source);
          await provider.release(1, {
            frames: providerFixture.completionFrames(["paired and repaired"]),
          });
        },
      },
      eventStep({ type: "agent_settled", aborted: false }),
      responseStep({
        type: "get_state",
        id: commandId(cell.variantId, "state-after"),
      }),
    ],
  };
}

function outputRecords(stdout) {
  return String(stdout ?? "")
    .split(/\r?\n/u)
    .filter(Boolean)
    .map((line) => JSON.parse(line));
}

function findVariant(records) {
  const id = records.find((record) => record.id?.startsWith("c04-02:"))?.id;
  return typeof id === "string" ? id.split(":", 3)[1] : null;
}

function responseById(records, variant, operation) {
  return records.find(
    (record) => record.type === "response" && record.id === commandId(variant, operation),
  );
}

function messageText(content) {
  if (typeof content === "string") return content;
  if (!Array.isArray(content)) return "";
  return content
    .filter((block) => block?.type === "text" && typeof block.text === "string")
    .map((block) => block.text)
    .join("");
}

function requestHasDanglingToolCall(request) {
  const messages = request?.body?.messages;
  if (!Array.isArray(messages)) return true;
  const pending = new Set();
  for (const message of messages) {
    if (message?.role === "system" || message?.role === "developer") continue;
    if (message?.role === "tool") {
      if (typeof message.tool_call_id === "string") pending.delete(message.tool_call_id);
      continue;
    }
    if (pending.size > 0) return true;
    if (message?.role === "assistant" && Array.isArray(message.tool_calls)) {
      for (const call of message.tool_calls) {
        if (typeof call?.id === "string") pending.add(call.id);
      }
    }
  }
  return pending.size > 0;
}

export async function projectInterruptedRepair(result) {
  const records = outputRecords(result.stdout);
  const variant = findVariant(records);
  const stored = variant === null ? undefined : runEvidence.get(evidenceKey(result.endpoint, variant));
  const history = stored?.provider?.history() ?? [];
  const documentAfter = stored
    ? await stored.historyFixture.projectSessionDocument(stored.source)
    : null;
  const firstMessages = Array.isArray(history[0]?.body?.messages) ? history[0].body.messages : [];
  const secondMessages = Array.isArray(history[1]?.body?.messages) ? history[1].body.messages : [];
  const danglingToolCallsInRequests = history.length === 0 ||
    history.some((request) => requestHasDanglingToolCall(request));

  const switchResp = variant === null ? undefined : responseById(records, variant, "switch");
  const stateAfter = variant === null ? undefined : responseById(records, variant, "state-after");
  const healthy = result.outcome?.status === "exited" &&
    result.outcome?.exitCode === 0 &&
    switchResp?.success === true &&
    stateAfter?.success === true;

  const isRust = result.endpoint !== "legacy-node";
  const v4 = documentAfter?.nativeV4 ?? null;
  const v4Healthy = !isRust || (
    v4 !== null &&
    v4.headerVersion === 4 &&
    v4.strictlyIncreasingSequence === true &&
    v4.lanes.includes("main")
  );

  if (variant === "interrupted-assistant-repair") {
    const entriesBefore = responseById(records, variant, "entries-before")?.data?.entries ?? [];
    const interruptedPreservedInEntries = entriesBefore.some(
      (entry) => entry?.id === "interrupted-assistant" && entry?.message?.stopReason === "aborted",
    );
    const interruptedPreservedOnDisk = (documentAfter?.entries ?? []).some(
      (entry) => entry?.id === "interrupted-assistant" && entry?.message?.stopReason === "aborted",
    );
    const interruptedAssistantSkippedFromProvider = firstMessages.length > 0 &&
      !firstMessages.some(
        (message) =>
          message?.role === "assistant" &&
          messageText(message.content).includes("partial interrupted draft"),
      );
    const followUpPresent = firstMessages.some(
      (message) =>
        message?.role === "user" &&
        messageText(message.content).includes("continue after interruption"),
    );
    const succeeded = healthy &&
      history.length === 1 &&
      !danglingToolCallsInRequests &&
      interruptedPreservedInEntries &&
      interruptedPreservedOnDisk &&
      interruptedAssistantSkippedFromProvider &&
      followUpPresent &&
      v4Healthy;
    return {
      variant,
      succeeded,
      provider: {
        requestCount: history.length,
        danglingToolCallsInRequests,
      },
      repaired: {
        interruptedAssistantSkippedFromProvider,
        interruptedAssistantPreservedInHistory: interruptedPreservedInEntries && interruptedPreservedOnDisk,
        followUpPresent,
      },
      liveToolPair: null,
    };
  }

  const followUpIndex = firstMessages.findIndex(
    (message) =>
      message?.role === "user" &&
      messageText(message.content).includes("continue with a live tool call"),
  );
  const repairedToolIndex = firstMessages.findIndex(
    (message) => message?.role === "tool" && message.tool_call_id === "dangling-call-1",
  );
  const danglingToolCallRepairedBeforeFollowUp = repairedToolIndex !== -1 &&
    followUpIndex !== -1 &&
    repairedToolIndex < followUpIndex;

  const barrierPairing = stored?.documentAtContinuationBarrier?.pairing;
  const persistedBeforeContinuationRequest = barrierPairing !== undefined &&
    barrierPairing.toolCallIds.includes("live-call-1") &&
    barrierPairing.toolResultIds.includes("live-call-1");
  const continuationIncludedToolResult = secondMessages.some(
    (message) => message?.role === "tool" && message.tool_call_id === "live-call-1",
  );

  const succeeded = healthy &&
    variant === "interrupted-tool-pair-repair" &&
    history.length === 2 &&
    !danglingToolCallsInRequests &&
    danglingToolCallRepairedBeforeFollowUp &&
    persistedBeforeContinuationRequest &&
    continuationIncludedToolResult &&
    v4Healthy;

  return {
    variant,
    succeeded,
    provider: {
      requestCount: history.length,
      danglingToolCallsInRequests,
    },
    repaired: {
      danglingToolCallRepairedBeforeFollowUp,
    },
    liveToolPair: {
      persistedBeforeContinuationRequest,
      continuationIncludedToolResult,
      barrierToolCallIds: barrierPairing?.toolCallIds ?? [],
      barrierToolResultIds: barrierPairing?.toolResultIds ?? [],
    },
  };
}

export async function inspectInterruptedRepairDocument(endpoint, variant) {
  const stored = runEvidence.get(evidenceKey(endpoint, variant));
  if (!stored) return null;
  return stored.historyFixture.projectSessionDocument(stored.source);
}

export const C04_02 = {
  createScenario({ cell }) {
    if (!variants.has(cell.variantId)) {
      throw new Error(`Unsupported C04-02 variant ${cell.variantId}`);
    }
    return {
      cell,
      mode: "rpc",
      arguments: [],
      environment: {},
      timeoutMs: 20_000,
      maxOutputBytes: 512 * 1024,
      normalizers: [...normalizers],
      normalizerContext: {},
      comparisonContract: {
        contract: "interrupted assistant omission, dangling tool-call repair, and paired tool persistence",
      },
      regressionReference: "crates/pi-session/src/history/projection.rs",
      prepareExport: "prepareInterruptedRepair",
      projectorExport: "projectInterruptedRepair",
    };
  },
};
