import { execFile } from "node:child_process";
import { writeFile } from "node:fs/promises";
import { join } from "node:path";
import { promisify } from "node:util";

const variants = new Set([
  "serial-tool-continuation",
  "parallel-tool-continuation",
]);
const providerEvidence = new Map();
const execFileAsync = promisify(execFile);

function evidenceKey(endpoint, variant) {
  return `${endpoint}\0${variant}`;
}

function commandId(variant, operation) {
  return `c02-02:${variant}:${operation}`;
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
    typeof supplied?.toolCallFrames === "function" &&
    typeof supplied?.completionFrames === "function"
  ) {
    return supplied;
  }
  return import(new URL("../fixtures/provider-script.mjs", import.meta.url));
}

function shellQuote(value) {
  return `'${value.replaceAll("'", `'\\''`)}'`;
}

function callsForVariant(variant, barriers) {
  if (variant === "serial-tool-continuation") {
    return [
      {
        id: "c02-call-1",
        name: "write",
        arguments: { path: "serial.txt", content: "before" },
      },
      {
        id: "c02-call-2",
        name: "edit",
        arguments: {
          path: "serial.txt",
          edits: [{ oldText: "before", newText: "after" }],
        },
      },
    ];
  }
  return [
    {
      id: "c02-call-1",
      name: "bash",
      arguments: { command: `read _ < ${shellQuote(barriers.first)}; printf first` },
    },
    {
      id: "c02-call-2",
      name: "bash",
      arguments: { command: `read _ < ${shellQuote(barriers.second)}; printf second` },
    },
  ];
}

export async function prepareToolContinuation({ sandbox, registry, cell, fixtures }) {
  if (!variants.has(cell.variantId)) throw new Error(`Unsupported C02-02 variant ${cell.variantId}`);
  const fixture = await scriptedProvider(fixtures);
  const provider = await fixture.ScriptedTurnServer.start();
  registry.registerCloseable(provider);
  providerEvidence.set(evidenceKey(cell.endpoint, cell.variantId), provider);
  const arguments_ = await fixture.configureScriptedProvider({
    sandbox,
    endpoint: cell.endpoint,
    baseUrl: provider.baseUrl,
  });
  const barriers = cell.variantId === "parallel-tool-continuation"
    ? {
        first: join(sandbox.cwd, "parallel-first.fifo"),
        second: join(sandbox.cwd, "parallel-second.fifo"),
      }
    : undefined;
  if (barriers !== undefined) {
    await execFileAsync("mkfifo", [barriers.first, barriers.second], { env: sandbox.env });
  }
  const calls = callsForVariant(cell.variantId, barriers);
  const parallelSteps = barriers === undefined
    ? []
    : [
        eventStep({
          type: "tool_execution_start",
          toolCallId: "c02-call-2",
        }),
        { control: () => writeFile(barriers.second, "go\n") },
        eventStep({
          type: "tool_execution_end",
          toolCallId: "c02-call-2",
        }),
        { control: () => writeFile(barriers.first, "go\n") },
        eventStep({
          type: "tool_execution_end",
          toolCallId: "c02-call-1",
        }),
      ];
  return {
    arguments: arguments_,
    rpcSteps: [
      responseStep({
        type: "prompt",
        id: commandId(cell.variantId, "prompt"),
        message: "Run the scripted tool batch.",
      }),
      {
        control: async () => {
          await provider.awaitRequest(0);
          await provider.release(0, { frames: fixture.toolCallFrames(calls) });
        },
      },
      ...parallelSteps,
      {
        control: async () => {
          await provider.awaitRequest(1);
          await provider.release(1, { frames: fixture.completionFrames(["done"]) });
        },
      },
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
  const id = records.find((record) => record.id?.startsWith("c02-02:"))?.id;
  return typeof id === "string" ? id.split(":", 3)[1] : null;
}

function providerHistory(result) {
  if (Array.isArray(result.providerHistory)) return result.providerHistory;
  const records = outputRecords(result);
  const variant = variantFromRecords(records);
  return providerEvidence.get(evidenceKey(result.endpoint, variant))?.history() ?? [];
}

function requestToolResults(request) {
  const messages = request?.body?.messages;
  if (!Array.isArray(messages)) return [];
  return messages
    .filter((message) => message?.role === "tool" && typeof message.tool_call_id === "string")
    .map((message) => message.tool_call_id);
}

export function projectToolContinuation(result) {
  const records = outputRecords(result);
  const variant = variantFromRecords(records);
  const history = providerHistory(result);
  const startOrder = records
    .filter((record) => record.type === "tool_execution_start")
    .map((record) => record.toolCallId);
  const endOrder = records
    .filter((record) => record.type === "tool_execution_end")
    .map((record) => record.toolCallId);
  const resultOrder = records
    .filter((record) => record.type === "message_end" && record.message?.role === "toolResult")
    .map((record) => record.message.toolCallId);
  const continuationResults = requestToolResults(history[1]);
  const resultsBeforeRequest = resultOrder.length > 0 &&
    resultOrder.every((toolCallId) => continuationResults.includes(toolCallId));
  const agentEnds = records.filter((record) => record.type === "agent_end");
  const settled = records.filter((record) => record.type === "agent_settled");
  const expectedEndOrder = variant === "parallel-tool-continuation"
    ? [...resultOrder].reverse()
    : resultOrder;
  const healthy = result.outcome?.status === "exited" && result.outcome?.exitCode === 0;
  const completeToolBatch = startOrder.length === 2 &&
    endOrder.length === 2 &&
    resultOrder.length === 2 &&
    new Set(resultOrder).size === 2;
  const orderingMatches = completeToolBatch &&
    startOrder.join("\0") === resultOrder.join("\0") &&
    endOrder.join("\0") === expectedEndOrder.join("\0");
  const terminalComplete = agentEnds.length === 1 &&
    settled.length === 1 &&
    settled[0].aborted === false &&
    agentEnds[0].willRetry === false;
  return {
    variant,
    succeeded: healthy &&
      variants.has(variant) &&
      history.length === 2 &&
      orderingMatches &&
      resultsBeforeRequest &&
      terminalComplete,
    tools: {
      startOrder,
      endOrder,
      resultOrder,
    },
    continuation: {
      resultsBeforeRequest,
      requestToolResultOrder: continuationResults,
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

export const C02_02 = {
  createScenario({ cell }) {
    if (!variants.has(cell.variantId)) throw new Error(`Unsupported C02-02 variant ${cell.variantId}`);
    return {
      cell,
      mode: "rpc",
      arguments: [],
      environment: {},
      timeoutMs: 15_000,
      maxOutputBytes: 1024 * 1024,
      normalizers: ["generated-uuids", "timestamps", "loopback-ports"],
      normalizerContext: {},
      comparisonContract: { contract: "tool execution and continuation semantics" },
      regressionReference: "crates/pi-agent/src/tool_scheduler.rs",
      prepareExport: "prepareToolContinuation",
      projectorExport: "projectToolContinuation",
    };
  },
};
