import { createHash } from "node:crypto";
import { readFile, stat } from "node:fs/promises";

const variants = new Set([
  "filesystem-mutation",
  "relative-path",
  "parent-relative-path",
  "home-relative-path",
  "absolute-path",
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

function providerFixture(fixtures) {
  const fixture = fixtures?.["provider-script"];
  if (
    typeof fixture?.ScriptedTurnServer?.start !== "function" ||
    typeof fixture?.configureScriptedProvider !== "function" ||
    typeof fixture?.toolCallFrames !== "function" ||
    typeof fixture?.completionFrames !== "function"
  ) {
    throw new TypeError("C03-01 requires the provider-script fixture");
  }
  return fixture;
}

function codingToolsFixture(fixtures) {
  const fixture = fixtures?.["coding-tools"];
  if (typeof fixture?.filesystemPlan !== "function") {
    throw new TypeError("C03-01 requires the coding-tools fixture");
  }
  return fixture;
}

export async function prepareFilesystemJourney({ sandbox, registry, cell, fixtures }) {
  if (!variants.has(cell.variantId)) throw new Error(`Unsupported C03-01 variant ${cell.variantId}`);
  const providerApi = providerFixture(fixtures);
  const codingTools = codingToolsFixture(fixtures);
  const provider = await providerApi.ScriptedTurnServer.start();
  registry.registerCloseable(provider);
  const plan = codingTools.filesystemPlan({ sandbox, variantId: cell.variantId });
  journeyEvidence.set(evidenceKey(cell.endpoint, cell.variantId), { provider, plan });
  const arguments_ = await providerApi.configureScriptedProvider({
    sandbox,
    endpoint: cell.endpoint,
    baseUrl: provider.baseUrl,
    retry: { enabled: false, maxRetries: 0, baseDelayMs: 0 },
    compaction: { enabled: false },
  });
  const controls = plan.turns.map((calls, index) => ({
    control: async () => {
      await provider.awaitRequest(index);
      await provider.release(index, { frames: providerApi.toolCallFrames(calls) });
    },
  }));
  controls.push({
    control: async () => {
      await provider.awaitRequest(plan.turns.length);
      await provider.release(plan.turns.length, {
        frames: providerApi.completionFrames(["filesystem journey complete"]),
      });
    },
  });
  return {
    arguments: arguments_,
    rpcSteps: [
      responseStep({
        type: "prompt",
        id: `c03-01:${cell.variantId}:prompt`,
        message: "Run the scripted filesystem journey.",
      }),
      ...controls,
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

function variantFromRecords(records) {
  const id = records.find((record) => record.id?.startsWith("c03-01:"))?.id;
  return typeof id === "string" ? id.split(":", 3)[1] : null;
}

function requestToolResultIds(request) {
  const messages = request?.body?.messages;
  if (!Array.isArray(messages)) return [];
  return messages
    .filter((message) => message?.role === "tool" && typeof message.tool_call_id === "string")
    .map((message) => message.tool_call_id);
}

export async function projectFilesystemJourney(result) {
  const records = outputRecords(result);
  const variant = variantFromRecords(records);
  const stored = journeyEvidence.get(evidenceKey(result.endpoint, variant));
  const plan = result.codingToolsEvidence?.plan ?? stored?.plan;
  if (plan === undefined) throw new Error("C03-01 filesystem evidence is unavailable");
  const bytes = await readFile(plan.actualPath);
  const metadata = await stat(plan.actualPath);
  const history = Array.isArray(result.providerHistory)
    ? result.providerHistory
    : stored?.provider.history() ?? [];
  const startOrder = records
    .filter((record) => record.type === "tool_execution_start")
    .map((record) => record.toolCallId);
  const endOrder = records
    .filter((record) => record.type === "tool_execution_end")
    .map((record) => record.toolCallId);
  const resultOrder = records
    .filter((record) => record.type === "message_end" && record.message?.role === "toolResult")
    .map((record) => record.message.toolCallId);
  const expectedOrder = plan.turns.flatMap((calls) => calls.map((call) => call.id));
  const continuationComplete = plan.turns.every((calls, index) => {
    const nextRequest = history[index + 1];
    const resultIds = requestToolResultIds(nextRequest);
    return calls.every((call) => resultIds.includes(call.id));
  });
  const agentEnds = records.filter((record) => record.type === "agent_end");
  const settled = records.filter((record) => record.type === "agent_settled");
  const healthy = result.outcome?.status === "exited" && result.outcome?.exitCode === 0;
  const orderingMatches = [startOrder, endOrder, resultOrder]
    .every((order) => order.join("\0") === expectedOrder.join("\0"));
  const terminalComplete = agentEnds.length === 1 &&
    agentEnds[0].willRetry === false &&
    settled.length === 1 &&
    settled[0].aborted === false;
  return {
    variant,
    succeeded: healthy &&
      variants.has(variant) &&
      bytes.equals(Buffer.from(plan.expectedContent)) &&
      history.length === plan.turns.length + 1 &&
      orderingMatches &&
      continuationComplete &&
      terminalComplete,
    sideEffect: {
      requestedPath: plan.requestedPath,
      actualPath: plan.actualPath,
      sha256: createHash("sha256").update(bytes).digest("hex"),
      bytes: bytes.toString("base64"),
      mode: metadata.mode & 0o777,
      exists: true,
    },
    tools: {
      startOrder,
      endOrder,
      resultOrder,
    },
    continuation: {
      complete: continuationComplete,
      requests: history.map(requestToolResultIds),
    },
    provider: {
      requestCount: history.length,
      requests: history,
    },
    terminal: {
      agentEnds: agentEnds.length,
      settled: settled.length,
      aborted: settled.at(-1)?.aborted ?? null,
    },
    events: records,
  };
}

export const C03_01 = {
  createScenario({ cell }) {
    if (!variants.has(cell.variantId)) throw new Error(`Unsupported C03-01 variant ${cell.variantId}`);
    return {
      cell,
      mode: "rpc",
      arguments: [],
      environment: {},
      timeoutMs: 15_000,
      maxOutputBytes: 1024 * 1024,
      normalizers: ["temp-paths", "timestamps"],
      normalizerContext: {},
      comparisonContract: { contract: "filesystem mutation and path semantics" },
      regressionReference: "plugins/tools/pi-plugin-read/src/lib.rs",
      prepareExport: "prepareFilesystemJourney",
      projectorExport: "projectFilesystemJourney",
    };
  },
};
