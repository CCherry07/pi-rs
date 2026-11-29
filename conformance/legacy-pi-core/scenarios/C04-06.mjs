import { createServer } from "node:http";
import { writeFile } from "node:fs/promises";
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

function assistantMessage(text, timestamp, totalTokens = 2) {
  return {
    role: "assistant",
    content: [{ type: "text", text }],
    api: "openai-completions",
    provider: "fixture",
    model: "fixture-model",
    usage: {
      input: totalTokens,
      output: 0,
      cacheRead: 0,
      cacheWrite: 0,
      totalTokens,
      cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
    },
    stopReason: "stop",
    timestamp,
    futureField: { keep: true },
  };
}

function entry(type, id, parentId, second, payload) {
  return {
    type,
    id,
    parentId,
    timestamp: `2025-01-01T00:00:0${second}.000Z`,
    ...payload,
  };
}

function recoveryFixture(cwd, variant) {
  const entries = [
    entry("message", "context-user", null, 1, {
      message: { role: "user", content: "original request", timestamp: 1 },
    }),
    entry("message", "context-assistant", "context-user", 2, {
      message: assistantMessage("original context", 2),
    }),
    entry("context_edit", "context-edit", "context-assistant", 3, {
      targetId: "context-assistant",
      replacement: { content: [{ type: "text", text: "edited context" }] },
    }),
    entry("usage", "usage-adjustment", "context-edit", 4, {
      kind: "recovery-fixture",
      provider: "fixture",
      model: "fixture-model",
      usage: {
        input: 3,
        output: 2,
        cacheRead: 1,
        cacheWrite: 1,
        totalTokens: 7,
        cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
      },
    }),
    entry("message", "second-user", "usage-adjustment", 5, {
      message: { role: "user", content: "second request", timestamp: 5 },
    }),
    entry("message", "second-assistant", "second-user", 6, {
      message: assistantMessage("second answer", 6, 0),
    }),
  ];
  if (variant === "branch-summary") {
    entries.push(entry("branch_summary", "branch-summary-entry", "second-assistant", 7, {
      fromId: "context-user",
      summary: "branch checkpoint",
      details: { source: "fixture" },
      usage: {
        input: 1,
        output: 1,
        cacheRead: 0,
        cacheWrite: 0,
        totalTokens: 2,
        cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
      },
    }));
  }
  return [
    JSON.stringify({
      type: "session",
      version: 3,
      id: `c04-06-${variant}`,
      timestamp: "2025-01-01T00:00:00.000Z",
      cwd,
    }),
    ...entries.map(JSON.stringify),
    "",
  ].join("\n");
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
        sendCompletion(response, requestCount === 1 ? "threshold answer" : "automatic summary", requestCount === 1 ? 75 : 4);
        return;
      }
      if (variant === "manual-compaction") {
        sendCompletion(response, "manual summary", 4);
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

async function writeProviderConfiguration(sandbox, baseUrl, variant) {
  await writeFile(join(sandbox.agentDir, "models.json"), JSON.stringify({
    providers: {
      fixture: {
        baseUrl,
        api: "openai-completions",
        apiKey: "fixture-key",
        models: [{
          id: "fixture-model",
          name: "Fixture Model",
          contextWindow: 80,
          maxTokens: 16,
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
}

function providerArguments(sandbox) {
  return [
    "--session-dir",
    sandbox.sessionDir,
    "--provider",
    "fixture",
    "--model",
    "fixture-model",
  ];
}

function prepareRecovery(variant) {
  return async ({ sandbox, registry }) => {
    const provider = await startProvider(variant, registry);
    await writeProviderConfiguration(sandbox, provider.baseUrl, variant);
    const arguments_ = providerArguments(sandbox);
    if (["manual-compaction", "branch-summary"].includes(variant)) {
      const source = join(sandbox.cwd, `${variant}.jsonl`);
      await writeFile(source, recoveryFixture(sandbox.cwd, variant));
      const commands = [
        {
          type: "switch_session",
          id: commandId(variant, "resume"),
          sessionPath: source,
        },
      ];
      if (variant === "manual-compaction") {
        commands.push(
          { type: "get_messages", id: commandId(variant, "messages") },
          { type: "get_session_stats", id: commandId(variant, "stats") },
        );
        commands.push({
          type: "compact",
          id: commandId(variant, "compact"),
          customInstructions: "preserve the recovery checkpoint",
        });
      }
      commands.push({ type: "get_entries", id: commandId(variant, "entries") });
      if (variant === "branch-summary") {
        commands.push(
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
  "branch-summary": ["resume", "entries", "messages", "stats"],
  "queue-ordering": ["prompt", "steer", "follow", "entries", "messages"],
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

export function projectRecovery(result) {
  const records = outputRecords(result);
  const variant = findVariant(records);
  const responses = variant === null ? [] : commandResponses(records, variant);
  const entries = variant === null
    ? []
    : response(records, variant, "entries")?.data?.entries ?? [];
  const messages = variant === null
    ? []
    : response(records, variant, "messages")?.data?.messages ?? [];
  const stats = variant === null ? undefined : response(records, variant, "stats")?.data;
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
  const operationIds = variant === null
    ? []
    : ["steer", "follow"]
      .map((operation) => response(records, variant, operation))
      .filter((record) => record?.success === true)
      .map((record) => record.id);
  const summaryPresent = compact?.summary !== undefined ||
    summaryEntry !== undefined ||
    compactionEnd?.result?.summary !== undefined;
  const automaticSummary = compactionEnd?.reason === "threshold" || compactionEnd?.reason === "overflow";
  const aborted = records.some((record) => record.type === "agent_settled" && record.aborted === true);
  const retained = [...(latestQueue?.steering ?? []), ...(latestQueue?.followUp ?? [])].length > 0;
  const retryRecovered = retryEnd?.success === true &&
    messages.some((message) => messageText(message) === "recovered answer");
  const complete = variant !== null && completeSuccessfulResponses(records, variant);
  const queueExactOnce = consumedQueueOrder.length === queuedTexts.length &&
    consumedQueueOrder.every((text, index) => text === queuedTexts[index]);
  const semanticComplete = variant === "manual-compaction"
    ? summaryPresent && edited !== undefined && (stats?.tokens?.total ?? stats?.totalTokens) === 9
    : variant === "branch-summary"
      ? summaryPresent && edited !== undefined && (stats?.tokens?.total ?? stats?.totalTokens) === 11
      : variant === "automatic-compaction"
        ? summaryPresent && automaticSummary
        : variant === "queue-ordering"
          ? queueExactOnce && operationIds.length === 2
          : variant === "abort-retains-queued-work"
            ? aborted && retained && state?.pendingMessageCount === 2 && operationIds.length === 2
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
      text: compact?.summary ?? summaryEntry?.summary ?? compactionEnd?.result?.summary ?? null,
    },
    context: {
      unknownExtensionRetained: edited !== undefined,
      editedText: messageText(edited),
      totalTokens: stats?.tokens?.total ?? stats?.totalTokens ?? null,
    },
    queue: {
      order: variant === "queue-ordering" ? consumedQueueOrder : retainedQueueOrder,
      operationIds,
      exactOnce: queueExactOnce,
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
