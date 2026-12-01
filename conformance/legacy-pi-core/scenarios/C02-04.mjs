const variants = new Set([
  "pre-header-cancellation",
  "mid-stream-cancellation",
  "context-overflow",
]);
const providerEvidence = new Map();

function evidenceKey(endpoint, variant) {
  return `${endpoint}\0${variant}`;
}

function commandId(variant, operation) {
  return `c02-04:${variant}:${operation}`;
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
    typeof supplied?.completionFrames === "function"
  ) {
    return supplied;
  }
  return import(new URL("../fixtures/provider-script.mjs", import.meta.url));
}

export async function prepareCancellation({ sandbox, registry, cell, fixtures }) {
  if (!variants.has(cell.variantId)) throw new Error(`Unsupported C02-04 variant ${cell.variantId}`);
  const fixture = await scriptedProvider(fixtures);
  const provider = await fixture.ScriptedTurnServer.start();
  registry.registerCloseable(provider);
  providerEvidence.set(evidenceKey(cell.endpoint, cell.variantId), provider);
  const arguments_ = await fixture.configureScriptedProvider({
    sandbox,
    endpoint: cell.endpoint,
    baseUrl: provider.baseUrl,
    retry: { enabled: false, maxRetries: 0, baseDelayMs: 0 },
    compaction: { enabled: false },
  });
  const prompt = responseStep({
    type: "prompt",
    id: commandId(cell.variantId, "prompt"),
    message: "Reach the scripted terminal state.",
  });
  if (cell.variantId === "context-overflow") {
    return {
      arguments: arguments_,
      rpcSteps: [
        prompt,
        {
          control: async () => {
            await provider.awaitRequest(0);
            await provider.release(0, {
              status: 400,
              headers: { "content-type": "application/json" },
              body: JSON.stringify({
                error: {
                  message: "Maximum context length exceeded.",
                  type: "invalid_request_error",
                  code: "context_length_exceeded",
                },
              }),
            });
          },
        },
        eventStep({ type: "agent_settled", aborted: false }),
      ],
    };
  }
  const controls = [{
    control: async () => {
      await provider.awaitRequest(0);
      if (cell.variantId === "mid-stream-cancellation") {
        await provider.release(0, {
          frames: fixture.completionFrames(["partial"], { terminal: false }),
          end: false,
        });
      }
    },
  }];
  const partialWait = cell.variantId === "mid-stream-cancellation"
    ? [eventStep({ type: "message_update" })]
    : [];
  return {
    arguments: arguments_,
    rpcSteps: [
      prompt,
      ...controls,
      ...partialWait,
      responseStep({ type: "abort", id: commandId(cell.variantId, "abort") }),
      { control: () => provider.awaitClientClose(0) },
      eventStep({ type: "agent_settled", aborted: true }),
    ],
  };
}

function outputRecords(result) {
  return String(result.stdout ?? "")
    .split(/\r?\n/u)
    .filter(Boolean)
    .map((line) => JSON.parse(line));
}

function variantFromRecords(records) {
  const id = records.find((record) => record.id?.startsWith("c02-04:"))?.id;
  return typeof id === "string" ? id.split(":", 3)[1] : null;
}

function observedTerminalClass(finalAssistant, updates) {
  if (finalAssistant?.stopReason === "aborted") {
    return updates.some((record) => record.assistantMessageEvent?.type === "text_delta")
      ? "cancelled-mid-stream"
      : "cancelled-before-headers";
  }
  if (
    finalAssistant?.stopReason === "error" &&
    /context(?:_| )length|maximum context length/iu.test(finalAssistant.errorMessage ?? "")
  ) {
    return "context-overflow";
  }
  return "unclassified";
}

function expectedTerminalClass(variant) {
  if (variant === "pre-header-cancellation") return "cancelled-before-headers";
  if (variant === "mid-stream-cancellation") return "cancelled-mid-stream";
  if (variant === "context-overflow") return "context-overflow";
  return null;
}

export function projectCancellation(result) {
  const records = outputRecords(result);
  const variant = variantFromRecords(records);
  const history = Array.isArray(result.providerHistory)
    ? result.providerHistory
    : providerEvidence.get(evidenceKey(result.endpoint, variant))?.history() ?? [];
  const updates = records.filter((record) => record.type === "message_update");
  const agentEnds = records.filter((record) => record.type === "agent_end");
  const settled = records.filter((record) => record.type === "agent_settled");
  const finalAssistant = records
    .filter((record) => record.type === "message_end" && record.message?.role === "assistant")
    .at(-1)?.message;
  const cancellation = variant === "pre-header-cancellation" || variant === "mid-stream-cancellation";
  const observedClass = observedTerminalClass(finalAssistant, updates);
  const expectedStop = cancellation ? "aborted" : "error";
  const partialMatches = variant === "mid-stream-cancellation"
    ? updates.some((record) => record.assistantMessageEvent?.type === "text_delta")
    : updates.length === 0;
  const requestMatches = history.length === 1 &&
    (cancellation ? history[0].clientAborted === true : history[0].state === "released");
  const overflowMatches = variant !== "context-overflow" ||
    /context(?:_| )length|maximum context length/iu.test(finalAssistant?.errorMessage ?? "");
  const terminalMatches = agentEnds.length === 1 &&
    agentEnds[0].willRetry === false &&
    settled.length === 1 &&
    settled[0].aborted === cancellation &&
    finalAssistant?.stopReason === expectedStop;
  const healthy = result.outcome?.status === "exited" && result.outcome?.exitCode === 0;
  return {
    variant,
    succeeded: healthy &&
      variants.has(variant) &&
      requestMatches &&
      partialMatches &&
      overflowMatches &&
      observedClass === expectedTerminalClass(variant) &&
      terminalMatches,
    provider: {
      requestCount: history.length,
      requests: history,
    },
    stream: {
      updateCount: updates.length,
      partialObserved: updates.some((record) => record.assistantMessageEvent?.type === "text_delta"),
    },
    terminal: {
      class: observedClass,
      agentEnds: agentEnds.length,
      settled: settled.length,
      aborted: settled.at(-1)?.aborted ?? null,
      stopReason: finalAssistant?.stopReason ?? null,
      errorMessage: finalAssistant?.errorMessage ?? null,
    },
    events: records,
  };
}

export const C02_04 = {
  createScenario({ cell }) {
    if (!variants.has(cell.variantId)) throw new Error(`Unsupported C02-04 variant ${cell.variantId}`);
    return {
      cell,
      mode: "rpc",
      arguments: [],
      environment: {},
      timeoutMs: 15_000,
      maxOutputBytes: 1024 * 1024,
      normalizers: ["generated-uuids", "timestamps", "loopback-ports"],
      normalizerContext: {},
      comparisonContract: { contract: "provider cancellation and context overflow terminal semantics" },
      regressionReference: "crates/pi-session/tests/activity_cancellation.rs",
      prepareExport: "prepareCancellation",
      projectorExport: "projectCancellation",
    };
  },
};
