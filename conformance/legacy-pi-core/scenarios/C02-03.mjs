const variants = new Set([
  "transient-provider-failure",
  "permanent-provider-failure",
  "bounded-retry",
]);
const providerEvidence = new Map();

function evidenceKey(endpoint, variant) {
  return `${endpoint}\0${variant}`;
}

function commandId(variant, operation) {
  return `c02-03:${variant}:${operation}`;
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

async function releaseFailure(provider, index, { permanent = false } = {}) {
  if (permanent) {
    await provider.release(index, {
      status: 400,
      headers: { "content-type": "application/json" },
      body: JSON.stringify({
        error: {
          message: "Invalid request for the scripted fixture.",
          type: "invalid_request_error",
          code: "invalid_request_error",
        },
      }),
    });
    return;
  }
  await provider.release(index, {
    status: 500,
    headers: { "content-type": "application/json" },
    body: JSON.stringify({
      error: { message: "Connection closed.", type: "server_error" },
    }),
  });
}

export async function prepareProviderFailure({ sandbox, registry, cell, fixtures }) {
  if (!variants.has(cell.variantId)) throw new Error(`Unsupported C02-03 variant ${cell.variantId}`);
  const fixture = await scriptedProvider(fixtures);
  const provider = await fixture.ScriptedTurnServer.start();
  registry.registerCloseable(provider);
  providerEvidence.set(evidenceKey(cell.endpoint, cell.variantId), provider);
  const arguments_ = await fixture.configureScriptedProvider({
    sandbox,
    endpoint: cell.endpoint,
    baseUrl: provider.baseUrl,
    retry: { enabled: true, maxRetries: 2, baseDelayMs: 0 },
    compaction: { enabled: false },
  });
  const controls = [];
  if (cell.variantId === "permanent-provider-failure") {
    controls.push({
      control: async () => {
        await provider.awaitRequest(0);
        await releaseFailure(provider, 0, { permanent: true });
      },
    });
  } else {
    const failures = cell.variantId === "bounded-retry" ? 3 : 1;
    for (let index = 0; index < failures; index += 1) {
      controls.push({
        control: async () => {
          await provider.awaitRequest(index);
          await releaseFailure(provider, index);
        },
      });
    }
    if (cell.variantId === "transient-provider-failure") {
      controls.push({
        control: async () => {
          await provider.awaitRequest(1);
          await provider.release(1, { frames: fixture.completionFrames(["recovered"]) });
        },
      });
    }
  }
  const terminalWait = cell.variantId === "permanent-provider-failure"
    ? []
    : [eventStep({
        type: "auto_retry_end",
        success: cell.variantId === "transient-provider-failure",
      })];
  return {
    arguments: arguments_,
    rpcSteps: [
      responseStep({
        type: "prompt",
        id: commandId(cell.variantId, "prompt"),
        message: "Classify the scripted provider failure.",
      }),
      ...controls,
      ...terminalWait,
      eventStep({ type: "agent_settled", aborted: false }),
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
  const id = records.find((record) => record.id?.startsWith("c02-03:"))?.id;
  return typeof id === "string" ? id.split(":", 3)[1] : null;
}

function expectedOutcome(variant) {
  if (variant === "transient-provider-failure") {
    return { requests: 2, retries: 1, willRetry: [true, false], finalStop: "stop" };
  }
  if (variant === "permanent-provider-failure") {
    return { requests: 1, retries: 0, willRetry: [false], finalStop: "error" };
  }
  if (variant === "bounded-retry") {
    return { requests: 3, retries: 2, willRetry: [true, true, false], finalStop: "error" };
  }
  return undefined;
}

function observedErrorClass(retryStarts, finalAssistant) {
  if (retryStarts.length > 0 && finalAssistant?.stopReason === "stop") return "transient";
  if (retryStarts.length > 0 && finalAssistant?.stopReason === "error") return "transient-exhausted";
  if (retryStarts.length === 0 && finalAssistant?.stopReason === "error") return "permanent";
  return "unclassified";
}

function expectedErrorClass(variant) {
  if (variant === "transient-provider-failure") return "transient";
  if (variant === "permanent-provider-failure") return "permanent";
  if (variant === "bounded-retry") return "transient-exhausted";
  return null;
}

export function projectProviderFailure(result) {
  const records = outputRecords(result);
  const variant = variantFromRecords(records);
  const expected = expectedOutcome(variant);
  const history = Array.isArray(result.providerHistory)
    ? result.providerHistory
    : providerEvidence.get(evidenceKey(result.endpoint, variant))?.history() ?? [];
  const retryStarts = records.filter((record) => record.type === "auto_retry_start");
  const retryEnds = records.filter((record) => record.type === "auto_retry_end");
  const agentEnds = records.filter((record) => record.type === "agent_end");
  const settled = records.filter((record) => record.type === "agent_settled");
  const finalAssistant = records
    .filter((record) => record.type === "message_end" && record.message?.role === "assistant")
    .at(-1)?.message;
  const observedClass = observedErrorClass(retryStarts, finalAssistant);
  const observedWillRetry = agentEnds.map((record) => record.willRetry);
  const retryEndMatches = variant === "permanent-provider-failure"
    ? retryEnds.length === 0
    : retryEnds.length === 1 &&
      retryEnds[0].success === (variant === "transient-provider-failure");
  const healthy = result.outcome?.status === "exited" && result.outcome?.exitCode === 0;
  const complete = expected !== undefined &&
    history.length === expected.requests &&
    retryStarts.length === expected.retries &&
    observedWillRetry.join("\0") === expected.willRetry.join("\0") &&
    finalAssistant?.stopReason === expected.finalStop &&
    observedClass === expectedErrorClass(variant) &&
    retryEndMatches &&
    settled.length === 1 &&
    settled[0].aborted === false;
  return {
    variant,
    succeeded: healthy && complete,
    error: {
      class: observedClass,
      message: finalAssistant?.errorMessage ?? null,
    },
    retry: {
      count: retryStarts.length,
      attempts: retryStarts.map((record) => record.attempt),
      terminal: retryEnds.at(-1) ?? null,
    },
    provider: {
      requestCount: history.length,
      requests: history,
    },
    terminal: {
      willRetry: observedWillRetry,
      agentEnds: agentEnds.length,
      settled: settled.length,
      stopReason: finalAssistant?.stopReason ?? null,
    },
    events: records,
  };
}

export const C02_03 = {
  createScenario({ cell }) {
    if (!variants.has(cell.variantId)) throw new Error(`Unsupported C02-03 variant ${cell.variantId}`);
    return {
      cell,
      mode: "rpc",
      arguments: [],
      environment: {},
      timeoutMs: 15_000,
      maxOutputBytes: 1024 * 1024,
      normalizers: ["generated-uuids", "timestamps", "loopback-ports"],
      normalizerContext: {},
      comparisonContract: { contract: "provider error classification and bounded retry semantics" },
      regressionReference: "crates/pi-session/src/runtime/tests.rs#transient_provider_failure_retries_without_reprojecting_failed_assistant",
      prepareExport: "prepareProviderFailure",
      projectorExport: "projectProviderFailure",
    };
  },
};
