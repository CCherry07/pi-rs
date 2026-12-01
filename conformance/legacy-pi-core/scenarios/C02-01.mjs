const variants = new Set(["text-stream", "terminal-metadata"]);
const runEvidence = new Map();

function evidenceKey(endpoint, variant) {
  return `${endpoint}\0${variant}`;
}

function commandId(variant, operation) {
  return `c02-01:${variant}:${operation}`;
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

async function sessionHistoryFixture(fixtures) {
  const supplied = fixtures?.["session-history"];
  if (
    typeof supplied?.listJsonlFiles === "function" &&
    typeof supplied?.projectSessionDocument === "function"
  ) {
    return supplied;
  }
  return import(new URL("../fixtures/session-history.mjs", import.meta.url));
}

export async function prepareTextStream({ sandbox, registry, cell, fixtures }) {
  if (!variants.has(cell.variantId)) {
    throw new Error(`Unsupported C02-01 variant ${cell.variantId}`);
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

  runEvidence.set(evidenceKey(cell.endpoint, cell.variantId), {
    sessionDir: sandbox.sessionDir,
    provider,
    historyFixture,
  });

  return {
    arguments: arguments_,
    rpcSteps: [
      responseStep({
        type: "prompt",
        id: commandId(cell.variantId, "prompt"),
        message: "Stream a greeting with terminal metadata.",
      }),
      {
        control: async () => {
          await provider.awaitRequest(0);
          await provider.release(0, {
            frames: providerFixture.completionFrames(
              ["Hello, ", "streaming ", "world!"],
              {
                id: "c02-01-fixture",
                usage: { prompt_tokens: 12, completion_tokens: 5, total_tokens: 17 },
              },
            ),
          });
        },
      },
      eventStep({ type: "agent_settled", aborted: false }),
      responseStep({
        type: "get_state",
        id: commandId(cell.variantId, "state"),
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
  const id = records.find((record) => record.id?.startsWith("c02-01:"))?.id;
  return typeof id === "string" ? id.split(":", 3)[1] : null;
}

function messageText(content) {
  if (typeof content === "string") return content;
  if (!Array.isArray(content)) return "";
  return content
    .filter((block) => block?.type === "text" && typeof block.text === "string")
    .map((block) => block.text)
    .join("");
}

export async function projectTextStream(result) {
  const records = outputRecords(result.stdout);
  const variant = findVariant(records);
  const stored = variant === null ? undefined : runEvidence.get(evidenceKey(result.endpoint, variant));
  const history = stored?.provider?.history() ?? [];

  const textDeltas = records
    .filter(
      (record) =>
        record.type === "message_update" &&
        record.assistantMessageEvent?.type === "text_delta" &&
        typeof record.assistantMessageEvent.delta === "string",
    )
    .map((record) => record.assistantMessageEvent.delta);

  const userEnd = records.find(
    (record) => record.type === "message_end" && record.message?.role === "user",
  );
  const assistantEnd = [...records]
    .reverse()
    .find((record) => record.type === "message_end" && record.message?.role === "assistant");
  const agentEnds = records.filter((record) => record.type === "agent_end");
  const settled = records.filter((record) => record.type === "agent_settled");
  const text = messageText(assistantEnd?.message?.content);
  const stopReason = assistantEnd?.message?.stopReason ?? null;
  const usage = assistantEnd?.message?.usage
    ? {
        input: assistantEnd.message.usage.input ?? 0,
        output: assistantEnd.message.usage.output ?? 0,
        totalTokens: assistantEnd.message.usage.totalTokens ?? 0,
      }
    : null;

  let historyMatchesTerminal = false;
  if (stored) {
    const files = await stored.historyFixture.listJsonlFiles(stored.sessionDir);
    if (files.length === 1) {
      const document = await stored.historyFixture.projectSessionDocument(files[0]);
      const lastAssistant = [...document.entries]
        .reverse()
        .find((entry) => entry?.type === "message" && entry?.message?.role === "assistant");
      historyMatchesTerminal = messageText(lastAssistant?.message?.content) === text &&
        lastAssistant?.message?.stopReason === stopReason;
    }
  }

  const healthy = result.outcome?.status === "exited" && result.outcome?.exitCode === 0;
  const ordered = userEnd !== undefined &&
    assistantEnd !== undefined &&
    records.indexOf(userEnd) < records.indexOf(assistantEnd);
  const streamTextMatches = textDeltas.length >= 2 && textDeltas.join("") === text;
  const usageMatches = usage?.input === 12 && usage?.output === 5 && usage?.totalTokens === 17;
  const terminalComplete = agentEnds.length === 1 &&
    settled.length === 1 &&
    settled[0].aborted === false &&
    stopReason === "stop";

  return {
    variant,
    succeeded: healthy &&
      variants.has(variant) &&
      history.length === 1 &&
      ordered &&
      text === "Hello, streaming world!" &&
      streamTextMatches &&
      usageMatches &&
      terminalComplete &&
      historyMatchesTerminal,
    text,
    stream: {
      deltaCount: textDeltas.length,
      joinedDeltas: textDeltas.join(""),
    },
    usage,
    terminal: {
      stopReason,
      agentEnds: agentEnds.length,
      settled: settled.length,
      aborted: settled.at(-1)?.aborted ?? null,
    },
    historyMatchesTerminal,
  };
}

export const C02_01 = {
  createScenario({ cell }) {
    if (!variants.has(cell.variantId)) {
      throw new Error(`Unsupported C02-01 variant ${cell.variantId}`);
    }
    return {
      cell,
      mode: "rpc",
      arguments: [],
      environment: {},
      timeoutMs: 15_000,
      maxOutputBytes: 512 * 1024,
      normalizers: ["generated-uuids", "timestamps", "loopback-ports"],
      normalizerContext: {},
      comparisonContract: {
        contract: "text streaming deltas, terminal metadata, and persisted history agreement",
      },
      regressionReference: "crates/pi-agent/src/stream_assembler.rs",
      prepareExport: "prepareTextStream",
      projectorExport: "projectTextStream",
    };
  },
};
