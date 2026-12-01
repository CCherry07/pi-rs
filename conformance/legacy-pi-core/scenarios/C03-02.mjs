const variants = new Set([
  "search-ordering",
  "search-context",
  "search-truncation",
]);
const journeyEvidence = new Map();

function evidenceKey(endpoint, variant) {
  return `${endpoint}\0${variant}`;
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

export async function prepareSearchJourney({ sandbox, registry, cell, fixtures }) {
  if (!variants.has(cell.variantId)) throw new Error(`Unsupported C03-02 variant ${cell.variantId}`);
  const providerApi = fixtures?.["provider-script"];
  const codingTools = fixtures?.["coding-tools"];
  if (
    typeof providerApi?.ScriptedTurnServer?.start !== "function" ||
    typeof providerApi?.configureScriptedProvider !== "function" ||
    typeof providerApi?.toolCallFrames !== "function" ||
    typeof providerApi?.completionFrames !== "function"
  ) {
    throw new TypeError("C03-02 requires the provider-script fixture");
  }
  if (typeof codingTools?.searchPlan !== "function") {
    throw new TypeError("C03-02 requires the coding-tools fixture");
  }
  const provider = await providerApi.ScriptedTurnServer.start();
  registry.registerCloseable(provider);
  const plan = await codingTools.searchPlan({ sandbox, variantId: cell.variantId });
  journeyEvidence.set(evidenceKey(cell.endpoint, cell.variantId), { provider, plan });
  const arguments_ = await providerApi.configureScriptedProvider({
    sandbox,
    endpoint: cell.endpoint,
    baseUrl: provider.baseUrl,
    retry: { enabled: false, maxRetries: 0, baseDelayMs: 0 },
    compaction: { enabled: false },
  });
  return {
    arguments: arguments_,
    rpcSteps: [
      responseStep({
        type: "prompt",
        id: `c03-02:${cell.variantId}:prompt`,
        message: "Run the scripted search journey.",
      }),
      {
        control: async () => {
          await provider.awaitRequest(0);
          await provider.release(0, { frames: providerApi.toolCallFrames(plan.turns[0]) });
        },
      },
      {
        control: async () => {
          await provider.awaitRequest(1);
          await provider.release(1, {
            frames: providerApi.completionFrames(["search journey complete"]),
          });
        },
      },
      { waitFor: { type: "agent_settled", aborted: false } },
    ],
  };
}

function outputRecords(result) {
  return String(result.stdout ?? "")
    .split(/\r?\n/u)
    .filter(Boolean)
    .map((line) => JSON.parse(line));
}

function toolResultText(message) {
  if (!Array.isArray(message?.content)) return "";
  return message.content
    .filter((block) => block?.type === "text")
    .map((block) => block.text)
    .join("\n");
}

export function projectSearchJourney(result) {
  const records = outputRecords(result);
  const id = records.find((record) => record.id?.startsWith("c03-02:"))?.id;
  const variant = typeof id === "string" ? id.split(":", 3)[1] : null;
  const outputs = Object.fromEntries(records
    .filter((record) => record.type === "message_end" && record.message?.role === "toolResult")
    .map((record) => [record.message.toolCallId, {
      toolName: record.message.toolName,
      text: toolResultText(record.message),
      details: record.message.details ?? null,
    }]));
  let contractMatches = false;
  if (variant === "search-ordering") {
    contractMatches = outputs["c03-ls"]?.text === "alpha.txt\nBeta.txt\nnested/" &&
      outputs["c03-find"]?.text === "alpha.txt\nBeta.txt\nnested/gamma.txt";
  } else if (variant === "search-context") {
    const text = outputs["c03-grep"]?.text ?? "";
    contractMatches = /before/u.test(text) && /needle/u.test(text) && /after/u.test(text);
  } else if (variant === "search-truncation") {
    contractMatches = (outputs["c03-grep"]?.text ?? "").includes("... [truncated]");
  }
  const starts = records.filter((record) => record.type === "tool_execution_start");
  const ends = records.filter((record) => record.type === "tool_execution_end");
  const agentEnds = records.filter((record) => record.type === "agent_end");
  const settled = records.filter((record) => record.type === "agent_settled");
  const stored = journeyEvidence.get(evidenceKey(result.endpoint, variant));
  const history = Array.isArray(result.providerHistory)
    ? result.providerHistory
    : stored?.provider.history() ?? [];
  const healthy = result.outcome?.status === "exited" && result.outcome?.exitCode === 0;
  return {
    variant,
    succeeded: healthy &&
      variants.has(variant) &&
      contractMatches &&
      starts.length === Object.keys(outputs).length &&
      ends.length === Object.keys(outputs).length &&
      ends.every((record) => record.isError === false) &&
      history.length === 2 &&
      agentEnds.length === 1 &&
      agentEnds[0].willRetry === false &&
      settled.length === 1 &&
      settled[0].aborted === false,
    search: {
      contractMatches,
      outputs,
    },
    provider: {
      requestCount: history.length,
      requests: history,
    },
    terminal: {
      agentEnds: agentEnds.length,
      settled: settled.length,
    },
    events: records,
  };
}

export const C03_02 = {
  createScenario({ cell }) {
    if (!variants.has(cell.variantId)) throw new Error(`Unsupported C03-02 variant ${cell.variantId}`);
    return {
      cell,
      mode: "rpc",
      arguments: [],
      environment: {},
      timeoutMs: 15_000,
      maxOutputBytes: 1024 * 1024,
      normalizers: ["temp-paths", "timestamps"],
      normalizerContext: {},
      comparisonContract: { contract: "search ordering context and truncation" },
      regressionReference: "plugins/tools/pi-plugin-grep/src/lib.rs",
      prepareExport: "prepareSearchJourney",
      projectorExport: "projectSearchJourney",
    };
  },
};
