import { createServer } from "node:http";
import { mkdir, writeFile } from "node:fs/promises";
import { join } from "node:path";

const normalizers = Object.freeze([
  "temp-paths",
  "generated-uuids",
  "timestamps",
]);

const prepareNames = Object.freeze({
  "manual-compaction": "prepareManualCompaction",
  "automatic-compaction": "prepareAutomaticCompaction",
  "branch-summary": "prepareBranchSummary",
  "queue-ordering": "prepareQueueOrdering",
  "abort-retains-queued-work": "prepareAbortRetainsQueuedWork",
  "retry-recovery": "prepareRetryRecovery",
});

function commandId(variant, operation) {
  return `c04-06:${variant}:${operation}`;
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

function waitForClientAbort(request, response) {
  if (request.aborted || response.destroyed) return Promise.resolve();
  return new Promise((resolve) => {
    const finish = () => {
      request.off("aborted", finish);
      response.off("close", finish);
      resolve();
    };
    request.once("aborted", finish);
    response.once("close", finish);
  });
}

function readRequest(request) {
  return new Promise((resolve, reject) => {
    const chunks = [];
    request.on("data", (chunk) => chunks.push(Buffer.from(chunk)));
    request.on("end", () => {
      try {
        resolve(JSON.parse(Buffer.concat(chunks).toString("utf8")));
      } catch (error) {
        reject(error);
      }
    });
    request.on("error", reject);
  });
}

function lastUserText(request) {
  const messages = request.messages ?? [];
  const message = [...messages].reverse().find((candidate) => candidate.role === "user");
  if (typeof message?.content === "string") return message.content;
  if (!Array.isArray(message?.content)) return "request";
  return message.content
    .filter((item) => item?.type === "text" && typeof item.text === "string")
    .map((item) => item.text)
    .join("");
}

function sendCompletion(response, text, totalTokens = 2) {
  const chunk = {
    id: "c04-fixture",
    object: "chat.completion.chunk",
    model: "fixture-model",
    choices: [{ index: 0, delta: { role: "assistant", content: text }, finish_reason: null }],
  };
  const end = {
    id: "c04-fixture",
    object: "chat.completion.chunk",
    model: "fixture-model",
    choices: [{ index: 0, delta: {}, finish_reason: "stop" }],
    usage: {
      prompt_tokens: Math.max(1, totalTokens - 1),
      completion_tokens: 1,
      total_tokens: totalTokens,
    },
  };
  response.writeHead(200, { "content-type": "text/event-stream" });
  response.end(`data: ${JSON.stringify(chunk)}\n\ndata: ${JSON.stringify(end)}\n\ndata: [DONE]\n\n`);
}

function startHeldCompletion(response) {
  const chunk = {
    id: "c04-held-fixture",
    object: "chat.completion.chunk",
    model: "fixture-model",
    choices: [{ index: 0, delta: { role: "assistant", content: "held" }, finish_reason: null }],
  };
  response.writeHead(200, { "content-type": "text/event-stream" });
  response.write(`data: ${JSON.stringify(chunk)}\n\n`);
}

function finishHeldCompletion(response) {
  const end = {
    id: "c04-held-fixture",
    object: "chat.completion.chunk",
    model: "fixture-model",
    choices: [{ index: 0, delta: {}, finish_reason: "stop" }],
    usage: { prompt_tokens: 1, completion_tokens: 1, total_tokens: 2 },
  };
  response.end(`data: ${JSON.stringify(end)}\n\ndata: [DONE]\n\n`);
}

async function startProvider(variant, registry) {
  let requestCount = 0;
  let releaseHeldRequest;
  const server = createServer(async (request, response) => {
    try {
      const body = await readRequest(request);
      requestCount += 1;
      if (variant === "retry-recovery" && requestCount === 1) {
        response.writeHead(500, { "content-type": "application/json" });
        response.end(JSON.stringify({ error: { message: "Connection closed.", type: "server_error" } }));
        return;
      }
      if (["queue-ordering", "abort-retains-queued-work"].includes(variant) && requestCount === 1) {
        startHeldCompletion(response);
        const released = Promise.withResolvers();
        releaseHeldRequest = released.resolve;
        const outcome = await Promise.race([
          released.promise.then(() => "released"),
          waitForClientAbort(request, response).then(() => "aborted"),
        ]);
        releaseHeldRequest = undefined;
        if (outcome === "released") finishHeldCompletion(response);
        return;
      }
      if (variant === "automatic-compaction") {
        sendCompletion(
          response,
          requestCount === 1 ? "threshold answer" : "automatic summary",
          requestCount === 1 ? 75 : 4,
        );
        return;
      }
      if (variant === "manual-compaction") {
        sendCompletion(response, "manual summary", 4);
        return;
      }
      if (variant === "branch-summary") {
        sendCompletion(response, "generated branch checkpoint", 4);
        return;
      }
      if (variant === "retry-recovery") {
        sendCompletion(response, "recovered answer", 4);
        return;
      }
      sendCompletion(response, `answer:${lastUserText(body)}`, 4);
    } catch (error) {
      if (!response.headersSent) response.writeHead(500, { "content-type": "text/plain" });
      response.end(error instanceof Error ? error.message : String(error));
    }
  });
  await new Promise((resolve, reject) => {
    server.once("error", reject);
    server.listen(0, "127.0.0.1", resolve);
  });
  registry.registerCloseable(server);
  const address = server.address();
  return {
    baseUrl: `http://127.0.0.1:${address.port}/v1`,
    release() {
      if (releaseHeldRequest === undefined) {
        throw new Error("Held provider request is unavailable");
      }
      releaseHeldRequest();
    },
  };
}

async function writeProviderConfiguration(sandbox, baseUrl, variant, endpoint) {
  const contextWindow = variant === "branch-summary" ? 32_000 : 80;
  await writeFile(join(sandbox.agentDir, "models.json"), JSON.stringify({
    providers: {
      fixture: {
        baseUrl,
        api: "openai-completions",
        apiKey: "fixture-key",
        models: [{
          id: "fixture-model",
          name: "Fixture Model",
          contextWindow,
          maxTokens: 128,
        }],
      },
    },
  }));
  await writeFile(join(sandbox.agentDir, "settings.json"), JSON.stringify({
    retry: { enabled: true, maxRetries: 2, baseDelayMs: 0 },
    compaction: {
      enabled: variant === "automatic-compaction",
      reserveTokens: 10,
      keepRecentTokens: 1,
    },
  }));
  if (endpoint !== "legacy-node") return undefined;
  const extensions = join(sandbox.agentDir, "extensions");
  await mkdir(extensions, { recursive: true });
  const extensionPath = join(extensions, "c04-recovery.mjs");
  await writeFile(extensionPath, `
export default function recoveryConformance(pi) {
  pi.registerCommand("c04-summary", {
    async handler(args, context) {
      const targetId = args.trim();
      if (targetId.length === 0) throw new Error("c04-summary requires an entry ID");
      const result = await context.navigateTree(targetId, {
        summarize: true,
        customInstructions: "Return the durable branch checkpoint.",
      });
      if (result.cancelled) throw new Error("c04-summary navigation was cancelled");
    },
  });
}
`);
  return extensionPath;
}

function providerArguments(sandbox, extensionPath) {
  const arguments_ = [
    "--session-dir",
    sandbox.sessionDir,
    "--provider",
    "fixture",
    "--model",
    "fixture-model",
  ];
  if (extensionPath !== undefined) arguments_.push("--extension", extensionPath);
  return arguments_;
}

async function sessionHistoryFixture(fixtures) {
  const supplied = fixtures?.["session-history"];
  if (typeof supplied?.materializeSessionHistory === "function") return supplied;
  return import(new URL("../fixtures/session-history.mjs", import.meta.url));
}

function prepareRecovery(variant) {
  return async ({ sandbox, registry, cell, fixtures }) => {
    const provider = await startProvider(variant, registry);
    const extensionPath = await writeProviderConfiguration(
      sandbox,
      provider.baseUrl,
      variant,
      cell.endpoint,
    );
    const arguments_ = providerArguments(sandbox, extensionPath);
    if (cell.endpoint === "legacy-node") arguments_.push("--agent-dir", sandbox.agentDir);
    if (["manual-compaction", "branch-summary"].includes(variant)) {
      const source = join(sandbox.cwd, `${variant}.jsonl`);
      const fixture = await sessionHistoryFixture(fixtures);
      await fixture.materializeSessionHistory({
        endpoint: cell.endpoint,
        scenarioId: "C04-06",
        variant,
        cwd: sandbox.cwd,
        path: source,
      });
      const commands = [{
        type: "switch_session",
        id: commandId(variant, "resume"),
        sessionPath: source,
      }];
      if (variant === "manual-compaction") {
        commands.push(
          { type: "get_messages", id: commandId(variant, "messages") },
          { type: "get_session_stats", id: commandId(variant, "stats") },
          {
            type: "compact",
            id: commandId(variant, "compact"),
            customInstructions: "preserve the recovery checkpoint",
          },
          { type: "get_entries", id: commandId(variant, "entries") },
        );
      } else {
        commands.push(
          { type: "get_entries", id: commandId(variant, "entries-before") },
          { type: "get_session_stats", id: commandId(variant, "stats-before") },
          cell.endpoint === "legacy-node"
            ? {
                type: "prompt",
                id: commandId(variant, "navigate"),
                message: "/c04-summary context-edit",
              }
            : {
                type: "navigate_tree",
                id: commandId(variant, "navigate"),
                entryId: "context-edit",
                summarize: true,
                customInstructions: "Return the durable branch checkpoint.",
              },
          { type: "get_entries", id: commandId(variant, "entries") },
          { type: "get_messages", id: commandId(variant, "messages") },
          { type: "get_session_stats", id: commandId(variant, "stats") },
        );
      }
      return { arguments: arguments_, rpcSteps: commands.map(responseStep) };
    }
    if (variant === "automatic-compaction") {
      return {
        arguments: arguments_,
        rpcSteps: [
          responseStep({
            type: "prompt",
            id: commandId(variant, "prompt"),
            message: "cross the compaction threshold",
          }),
          eventStep({ type: "compaction_end", aborted: false }),
          eventStep({ type: "agent_settled", aborted: false }),
          responseStep({ type: "get_entries", id: commandId(variant, "entries") }),
        ],
      };
    }
    if (["queue-ordering", "abort-retains-queued-work"].includes(variant)) {
      const steps = [
        responseStep({ type: "prompt", id: commandId(variant, "prompt"), message: "first active" }),
        eventStep({ type: "message_update" }),
        responseStep({ type: "steer", id: commandId(variant, "steer"), message: "steer second" }),
        responseStep({ type: "follow_up", id: commandId(variant, "follow"), message: "follow third" }),
      ];
      if (variant === "queue-ordering") {
        steps.push(
          { control: provider.release },
          eventStep({ type: "agent_settled", aborted: false }),
          responseStep({ type: "get_entries", id: commandId(variant, "entries") }),
          responseStep({ type: "get_messages", id: commandId(variant, "messages") }),
          responseStep({ type: "get_state", id: commandId(variant, "state") }),
        );
      } else {
        steps.push(
          responseStep({ type: "abort", id: commandId(variant, "abort") }),
          eventStep({ type: "agent_settled", aborted: true }),
          responseStep({ type: "get_state", id: commandId(variant, "state") }),
        );
      }
      return { arguments: arguments_, rpcSteps: steps };
    }
    return {
      arguments: arguments_,
      rpcSteps: [
        responseStep({ type: "prompt", id: commandId(variant, "prompt"), message: "retry this request" }),
        eventStep({ type: "auto_retry_end", success: true }),
        eventStep({ type: "agent_settled", aborted: false }),
        responseStep({ type: "get_messages", id: commandId(variant, "messages") }),
      ],
    };
  };
}

export const prepareManualCompaction = prepareRecovery("manual-compaction");
export const prepareAutomaticCompaction = prepareRecovery("automatic-compaction");
export const prepareBranchSummary = prepareRecovery("branch-summary");
export const prepareQueueOrdering = prepareRecovery("queue-ordering");
export const prepareAbortRetainsQueuedWork = prepareRecovery("abort-retains-queued-work");
export const prepareRetryRecovery = prepareRecovery("retry-recovery");

function outputRecords(result) {
  return String(result.stdout ?? "")
    .split(/\r?\n/u)
    .filter(Boolean)
    .map((line) => JSON.parse(line));
}

function findVariant(records) {
  const id = records.find((record) => record.id?.startsWith("c04-06:"))?.id;
  return typeof id === "string" ? id.split(":", 3)[1] : null;
}

function commandResponses(records, variant) {
  const prefix = `c04-06:${variant}:`;
  return records.filter(
    (record) => record.type === "response" && record.id?.startsWith(prefix),
  );
}

function response(records, variant, operation) {
  return records.find(
    (record) => record.type === "response" && record.id === commandId(variant, operation),
  );
}

const requiredOperations = Object.freeze({
  "manual-compaction": ["resume", "messages", "stats", "compact", "entries"],
  "automatic-compaction": ["prompt", "entries"],
  "branch-summary": [
    "resume",
    "entries-before",
    "stats-before",
    "navigate",
    "entries",
    "messages",
    "stats",
  ],
  "queue-ordering": ["prompt", "steer", "follow", "entries", "messages", "state"],
  "abort-retains-queued-work": ["prompt", "steer", "follow", "abort", "state"],
  "retry-recovery": ["prompt", "messages"],
});

function completeSuccessfulResponses(records, variant) {
  const operations = requiredOperations[variant] ?? [];
  return operations.length > 0 && operations.every((operation) => {
    const matches = records.filter(
      (record) => record.type === "response" && record.id === commandId(variant, operation),
    );
    return matches.length === 1 && matches[0].success === true;
  });
}

function messageText(message) {
  if (typeof message?.content === "string") return message.content;
  if (!Array.isArray(message?.content)) return null;
  return message.content
    .filter((item) => item?.type === "text" && typeof item.text === "string")
    .map((item) => item.text)
    .join("");
}

function totalTokens(stats) {
  return stats?.tokens?.total ?? stats?.totalTokens ?? null;
}

export function projectRecovery(result) {
  const records = outputRecords(result);
  const variant = findVariant(records);
  const responses = variant === null ? [] : commandResponses(records, variant);
  const entries = variant === null
    ? []
    : response(records, variant, "entries")?.data?.entries ?? [];
  const entriesBefore = variant === null
    ? []
    : response(records, variant, "entries-before")?.data?.entries ?? [];
  const messages = variant === null
    ? []
    : response(records, variant, "messages")?.data?.messages ?? [];
  const stats = variant === null ? undefined : response(records, variant, "stats")?.data;
  const statsBefore = variant === null ? undefined : response(records, variant, "stats-before")?.data;
  const state = variant === null ? undefined : response(records, variant, "state")?.data;
  const compact = variant === null ? undefined : response(records, variant, "compact")?.data;
  const compactionEnd = records.find(
    (record) => record.type === "compaction_end" && record.aborted === false,
  );
  const summaryEntry = entries.find(
    (entry) => entry.type === "compaction" || entry.type === "branch_summary",
  );
  const queueUpdates = records.filter((record) => record.type === "queue_update");
  const latestQueue = queueUpdates.at(-1);
  const retainedQueueOrder = [
    ...(latestQueue?.steering ?? []),
    ...(latestQueue?.followUp ?? []),
  ];
  const retryStarts = records.filter((record) => record.type === "auto_retry_start");
  const retryEnd = records.find((record) => record.type === "auto_retry_end");
  const edited = messages.find((message) => message.futureField?.keep === true);
  const queuedTexts = ["steer second", "follow third"];
  const consumedQueueEntries = entries.filter(
    (entry) => queuedTexts.includes(messageText(entry.message)),
  );
  const consumedQueueOrder = consumedQueueEntries.map((entry) => messageText(entry.message));
  const accepted = variant === null
    ? []
    : ["steer", "follow"]
      .map((operation) => response(records, variant, operation))
      .filter((record) => record?.success === true)
      .map((record) => record.command === "follow_up" ? "follow-up" : record.command);
  const summaryPresent = compact?.summary !== undefined ||
    summaryEntry !== undefined ||
    compactionEnd?.result?.summary !== undefined;
  const automaticSummary = compactionEnd?.reason === "threshold" || compactionEnd?.reason === "overflow";
  const aborted = records.some((record) => record.type === "agent_settled" && record.aborted === true);
  const retained = retainedQueueOrder.length > 0;
  const retryRecovered = retryEnd?.success === true &&
    messages.some((message) => messageText(message) === "recovered answer");
  const tokensAfter = totalTokens(stats);
  const tokensBefore = totalTokens(statsBefore);
  const summaryGenerated = !entriesBefore.some((entry) => entry.type === "branch_summary") &&
    summaryEntry?.type === "branch_summary" &&
    summaryEntry.summary?.endsWith("generated branch checkpoint") &&
    Number.isFinite(tokensBefore) &&
    Number.isFinite(tokensAfter) &&
    tokensAfter > tokensBefore;
  const complete = variant !== null && completeSuccessfulResponses(records, variant);
  const queueExactOnce = consumedQueueOrder.length === queuedTexts.length &&
    consumedQueueOrder.every((text, index) => text === queuedTexts[index]) &&
    queuedTexts.every((text) => consumedQueueOrder.filter((candidate) => candidate === text).length === 1);
  const semanticComplete = variant === "manual-compaction"
    ? summaryPresent && edited !== undefined && tokensAfter === 9
    : variant === "branch-summary"
      ? summaryPresent && summaryGenerated && edited !== undefined
      : variant === "automatic-compaction"
        ? summaryPresent && automaticSummary
        : variant === "queue-ordering"
          ? queueExactOnce && accepted.join("\0") === ["steer", "follow-up"].join("\0")
          : variant === "abort-retains-queued-work"
            ? aborted && retained && state?.pendingMessageCount === 2 &&
              accepted.join("\0") === ["steer", "follow-up"].join("\0")
            : variant === "retry-recovery"
              ? retryStarts.length === 1 && retryRecovered
              : false;
  return {
    variant,
    succeeded: result.outcome?.status === "exited" &&
      result.outcome?.exitCode === 0 &&
      complete &&
      responses.length === requiredOperations[variant]?.length &&
      semanticComplete,
    summary: {
      present: summaryPresent,
      automatic: automaticSummary,
      generated: summaryGenerated,
      text: compact?.summary ?? summaryEntry?.summary ?? compactionEnd?.result?.summary ?? null,
    },
    context: {
      unknownExtensionRetained: edited !== undefined,
      editedText: messageText(edited),
      totalTokens: tokensAfter,
      tokensBeforeSummary: tokensBefore,
    },
    queue: {
      order: variant === "queue-ordering" ? consumedQueueOrder : retainedQueueOrder,
      accepted,
      disposition: variant === "queue-ordering"
        ? "delivered"
        : variant === "abort-retains-queued-work"
          ? "retained"
          : null,
      exactlyOnce: variant === "queue-ordering" && queueExactOnce,
    },
    abort: {
      aborted,
      retained,
    },
    retry: {
      attempts: retryStarts.length,
      recovered: retryRecovered,
    },
  };
}

export const C04_06 = {
  createScenario({ cell }) {
    const prepareExport = prepareNames[cell.variantId];
    if (prepareExport === undefined) {
      throw new Error(`Unsupported C04-06 variant ${cell.variantId}`);
    }
    return {
      cell,
      mode: "rpc",
      arguments: [],
      environment: {},
      timeoutMs: 20_000,
      maxOutputBytes: 1024 * 1024,
      normalizers: [...normalizers],
      normalizerContext: {},
      comparisonContract: {
        contract: "compaction, branch summary, queue, abort, retry, and recovered context semantics",
      },
      regressionReference: "crates/pi-rpc/tests/commands.rs",
      prepareExport,
      projectorExport: "projectRecovery",
    };
  },
};
