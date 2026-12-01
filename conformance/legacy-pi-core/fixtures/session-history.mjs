import { mkdir, readdir, readFile, writeFile } from "node:fs/promises";
import { dirname, join } from "node:path";

const RUST_ENDPOINTS = new Set(["rust-standalone", "rust-node"]);

function timestamp(second) {
  return `2025-01-01T00:00:${String(second).padStart(2, "0")}.000Z`;
}

function userMessage(text, second) {
  return { role: "user", content: text, timestamp: second * 1_000 };
}

function assistantMessage(text, second, totalTokens = 2, extensions = {}) {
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
    timestamp: second * 1_000,
    ...extensions,
  };
}

function legacyEntry(type, id, parentId, second, payload) {
  return { type, id, parentId, timestamp: timestamp(second), ...payload };
}

function rustEntry(type, id, parentId, seq, payload) {
  return {
    kind: "entry",
    lane: "main",
    type,
    id,
    seq,
    parentId,
    timestamp: timestamp(seq),
    ...payload,
  };
}

function navigationEntries(entry, moveLane) {
  const branchOffset = moveLane === undefined ? 0 : 1;
  return [
    entry("message", "root-user", null, 1, { message: userMessage("root question", 1) }),
    entry("message", "root-assistant", "root-user", 2, {
      message: assistantMessage("root answer", 2),
    }),
    entry("message", "branch-a-user", "root-assistant", 3, {
      message: userMessage("branch a", 3),
    }),
    entry("message", "branch-a-assistant", "branch-a-user", 4, {
      message: assistantMessage("branch a answer", 4),
    }),
    ...(moveLane === undefined ? [] : [moveLane(5, "root-assistant")]),
    entry("message", "branch-b-user", "root-assistant", 5 + branchOffset, {
      message: userMessage("branch b", 5),
    }),
    entry("message", "branch-b-assistant", "branch-b-user", 6 + branchOffset, {
      message: assistantMessage("branch b answer", 6),
    }),
  ];
}

function rustLane(seq, leafId) {
  return { kind: "lane", seq, lane: "main", leafId };
}

function recoveryEntries(entry, usageRecord) {
  return [
    entry("message", "context-user", null, 1, {
      message: userMessage("original request", 1),
    }),
    entry("message", "context-assistant", "context-user", 2, {
      message: assistantMessage("original context", 2, 2, { futureField: { keep: true } }),
    }),
    entry("context_edit", "context-edit", "context-assistant", 3, {
      targetId: "context-assistant",
      replacement: { content: [{ type: "text", text: "edited context" }] },
    }),
    usageRecord(),
    entry("message", "second-user", "context-edit", 5, {
      message: userMessage("second request", 5),
    }),
    entry("message", "second-assistant", "second-user", 6, {
      message: assistantMessage("second answer", 6, 0),
    }),
  ];
}

function legacyHistory(cwd, scenarioId, variant) {
  const entries = scenarioId === "C04-05"
    ? navigationEntries(legacyEntry)
    : recoveryEntries(legacyEntry, () => legacyEntry(
        "usage",
        "usage-adjustment",
        "context-edit",
        4,
        {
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
        },
      ));
  return [
    {
      type: "session",
      version: 3,
      id: `${scenarioId.toLowerCase()}-${variant}`,
      timestamp: timestamp(0),
      cwd,
    },
    ...entries,
  ];
}

function rustHistory(cwd, scenarioId, variant) {
  const entries = scenarioId === "C04-05"
    ? navigationEntries(rustEntry, rustLane)
    : recoveryEntries(rustEntry, () => ({
        kind: "record",
        type: "usage",
        id: "usage-adjustment",
        seq: 4,
        lane: "main",
        timestamp: timestamp(4),
        usage: {
          input: 3,
          output: 2,
          cacheRead: 1,
          cacheWrite: 1,
          totalTokens: 7,
          cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
        },
        cause: "adjustment",
        entryId: "context-assistant",
        details: { kind: "recovery-fixture" },
      }));
  return [
    {
      kind: "header",
      version: 4,
      id: `${scenarioId.toLowerCase()}-${variant}`,
      createdAt: 1_735_689_600_000,
      cwd,
    },
    ...entries,
  ];
}

export async function materializeSessionHistory({ endpoint, scenarioId, variant, cwd, path }) {
  if (endpoint !== "legacy-node" && !RUST_ENDPOINTS.has(endpoint)) {
    throw new Error(`Unsupported product endpoint ${endpoint}`);
  }
  if (!new Set(["C04-05", "C04-06"]).has(scenarioId)) {
    throw new Error(`Unsupported session-history scenario ${scenarioId}`);
  }
  const legacy = endpoint === "legacy-node";
  const records = legacy
    ? legacyHistory(cwd, scenarioId, variant)
    : rustHistory(cwd, scenarioId, variant);
  await mkdir(dirname(path), { recursive: true });
  await writeFile(path, `${records.map(JSON.stringify).join("\n")}\n`);
  return Object.freeze({
    path,
    format: legacy ? "coding-agent-v3" : "pi-rs-v4",
    entryIds: Object.freeze(records.filter((record) =>
      record.kind === "entry" || (record.kind === undefined && record.type !== "session")
    ).map((record) => record.id)),
  });
}

export async function materializeInterruptedHistory({ cwd, path }) {
  const user = {
    role: "user",
    content: "recover interrupted work",
    timestamp: 1,
    futureField: { keep: true },
  };
  const records = [
    {
      kind: "header",
      version: 4,
      id: "interrupted-product-session",
      createdAt: 1_735_689_600_000,
      cwd,
    },
    {
      kind: "record",
      type: "operation_started",
      id: "interrupted-run",
      seq: 1,
      lane: "main",
      timestamp: timestamp(1),
      sourceLeafId: null,
      intent: {
        kind: "run",
        originalPrompt: [user],
        initialMessages: [{ id: "initial-user", type: "message", message: user }],
      },
    },
    {
      kind: "record",
      type: "write_deferred",
      id: "accepted-write",
      seq: 2,
      lane: "main",
      timestamp: timestamp(2),
      runId: "interrupted-run",
      target: {
        id: "accepted-entry",
        type: "custom",
        customType: "accepted",
        data: { value: true },
      },
    },
  ];
  await mkdir(dirname(path), { recursive: true });
  await writeFile(path, `${records.map(JSON.stringify).join("\n")}\n`);
  return Object.freeze({ path, format: "pi-rs-v4" });
}

const KNOWN_MESSAGE_KEYS = new Set([
  "role",
  "content",
  "api",
  "provider",
  "model",
  "usage",
  "stopReason",
  "rawStopReason",
  "errorMessage",
  "timestamp",
  "toolCallId",
  "toolName",
  "isError",
  "details",
  "durationMs",
  "addedToolNames",
  "customType",
  "display",
  "command",
  "output",
  "exitCode",
  "cancelled",
  "truncated",
  "fullOutputPath",
  "excludeFromContext",
  "responseId",
  "deferred",
]);

function persistenceEntries(entry, scenarioId, variant) {
  if (scenarioId === "C04-02" && variant === "interrupted-assistant-repair") {
    return [
      entry("message", "seed-user", null, 1, {
        message: userMessage("first question", 1),
      }),
      entry("message", "interrupted-assistant", "seed-user", 2, {
        message: {
          ...assistantMessage("partial interrupted draft", 2, 1),
          stopReason: "aborted",
          errorMessage: "Request was aborted",
        },
      }),
    ];
  }
  if (scenarioId === "C04-02" && variant === "interrupted-tool-pair-repair") {
    return [
      entry("message", "seed-user", null, 1, {
        message: userMessage("run interrupted tool", 1),
      }),
      entry("message", "dangling-assistant", "seed-user", 2, {
        message: {
          ...assistantMessage("", 2, 1),
          content: [{
            type: "toolCall",
            id: "dangling-call-1",
            name: "read",
            arguments: { path: "missing.txt" },
          }],
          stopReason: "toolUse",
        },
      }),
    ];
  }
  if (scenarioId === "C04-03" && variant === "native-v4-reopen") {
    return [
      entry("message", "seed-user", null, 1, {
        message: userMessage("seed reopen prompt", 1),
      }),
      entry("message", "seed-assistant", "seed-user", 2, {
        message: assistantMessage("seed reopen answer", 2, 2, {
          futureExtension: { schema: "vnext", keep: true },
        }),
      }),
      entry("thinking_level_change", "seed-thinking", "seed-assistant", 3, {
        thinkingLevel: "high",
      }),
      entry("model_change", "seed-model", "seed-thinking", 4, {
        provider: "fixture",
        modelId: "fixture-model-alt",
      }),
      entry("custom", "seed-custom", "seed-model", 5, {
        customType: "conformance.extension",
        data: { marker: "preserved", count: 2 },
      }),
    ];
  }
  throw new Error(`Unsupported persistence fixture ${scenarioId}/${variant}`);
}

export async function materializePersistenceHistory({ endpoint, scenarioId, variant, cwd, path }) {
  if (endpoint !== "legacy-node" && !RUST_ENDPOINTS.has(endpoint)) {
    throw new Error(`Unsupported product endpoint ${endpoint}`);
  }
  const legacy = endpoint === "legacy-node";
  const entries = persistenceEntries(legacy ? legacyEntry : rustEntry, scenarioId, variant);
  const header = legacy
    ? {
        type: "session",
        version: 3,
        id: `${scenarioId.toLowerCase()}-${variant}`,
        timestamp: timestamp(0),
        cwd,
      }
    : {
        kind: "header",
        version: 4,
        id: `${scenarioId.toLowerCase()}-${variant}`,
        createdAt: 1_735_689_600_000,
        cwd,
      };
  const records = [header, ...entries];
  await mkdir(dirname(path), { recursive: true });
  await writeFile(path, `${records.map(JSON.stringify).join("\n")}\n`);
  return Object.freeze({
    path,
    format: legacy ? "coding-agent-v3" : "pi-rs-v4",
    entryIds: Object.freeze(entries.map((record) => record.id)),
    initialMaxSequence: legacy ? null : entries.length,
  });
}

export async function listJsonlFiles(directory) {
  try {
    const names = await readdir(directory);
    return names
      .filter((name) => name.endsWith(".jsonl"))
      .sort()
      .map((name) => join(directory, name));
  } catch (error) {
    if (error && typeof error === "object" && error.code === "ENOENT") return [];
    throw error;
  }
}

export async function projectSessionDocument(filePath) {
  let rawText;
  try {
    rawText = await readFile(filePath, "utf8");
  } catch (error) {
    if (error && typeof error === "object" && error.code === "ENOENT") {
      return {
        exists: false,
        path: filePath,
        format: null,
        headerVersion: null,
        rawLineCount: 0,
        rawLines: [],
        entries: [],
        pairing: {
          toolCallIds: [],
          toolResultIds: [],
          pairedToolCallIds: [],
          danglingToolCallIds: [],
        },
        unknownExtensions: [],
        customEntries: [],
        reopenedContext: { model: null, thinkingLevel: null, messageRoles: [] },
        nativeV4: null,
      };
    }
    throw error;
  }
  const rawLines = rawText.split(/\r?\n/u).filter((line) => line.length > 0);
  const parsed = rawLines.map((line) => JSON.parse(line));
  const header = parsed[0] ?? null;
  const isV4 = header?.kind === "header" && header?.version === 4;
  const isV3 = header?.type === "session" && header?.version === 3;
  const format = isV4 ? "pi-rs-v4" : isV3 ? "coding-agent-v3" : "unknown";
  const body = parsed.slice(1);
  const entries = isV4
    ? body.filter((item) => item.kind === "entry")
    : body;

  const toolCallIds = [];
  const toolResultIds = [];
  const unknownExtensions = [];
  const customEntries = [];
  const messageRoles = [];
  let model = null;
  let thinkingLevel = null;

  for (const entry of entries) {
    if (entry.type === "model_change") {
      model = { provider: entry.provider ?? null, modelId: entry.modelId ?? null };
    } else if (entry.type === "thinking_level_change") {
      thinkingLevel = entry.thinkingLevel ?? null;
    } else if (entry.type === "custom") {
      customEntries.push({
        id: entry.id ?? null,
        customType: entry.customType ?? null,
        data: entry.data ?? null,
      });
    } else if (entry.type === "message" && entry.message && typeof entry.message === "object") {
      const message = entry.message;
      if (typeof message.role === "string") messageRoles.push(message.role);
      if (message.role === "assistant") {
        if (typeof message.provider === "string" && typeof message.model === "string") {
          model = { provider: message.provider, modelId: message.model };
        }
        if (Array.isArray(message.content)) {
          for (const block of message.content) {
            if (block?.type === "toolCall" && typeof block.id === "string") {
              toolCallIds.push(block.id);
            }
          }
        }
      } else if (message.role === "toolResult" && typeof message.toolCallId === "string") {
        toolResultIds.push(message.toolCallId);
      }
      const extraFields = {};
      for (const [key, value] of Object.entries(message)) {
        if (!KNOWN_MESSAGE_KEYS.has(key)) extraFields[key] = value;
      }
      if (Object.keys(extraFields).length > 0) {
        unknownExtensions.push({ entryId: entry.id ?? null, fields: extraFields });
      }
    }
  }

  const resultSet = new Set(toolResultIds);
  const pairedToolCallIds = toolCallIds.filter((id) => resultSet.has(id));
  const danglingToolCallIds = toolCallIds.filter((id) => !resultSet.has(id));

  let nativeV4 = null;
  if (isV4) {
    const lanes = [...new Set(
      body
        .map((item) => item.lane)
        .filter((lane) => typeof lane === "string" && lane.length > 0),
    )];
    const sequences = body
      .map((item) => item.seq)
      .filter((seq) => typeof seq === "number" && Number.isInteger(seq));
    let strictlyIncreasingSequence = sequences.length > 0;
    for (let index = 1; index < sequences.length; index += 1) {
      if (sequences[index] <= sequences[index - 1]) {
        strictlyIncreasingSequence = false;
        break;
      }
    }
    const maxSequence = sequences.length > 0 ? sequences[sequences.length - 1] : 0;
    nativeV4 = {
      headerVersion: header.version,
      lanes,
      sequences,
      strictlyIncreasingSequence,
      maxSequence,
      nextSequence: maxSequence + 1,
    };
  }

  return {
    exists: true,
    path: filePath,
    format,
    headerVersion: header?.version ?? null,
    rawLineCount: rawLines.length,
    rawLines,
    entries,
    pairing: {
      toolCallIds,
      toolResultIds,
      pairedToolCallIds,
      danglingToolCallIds,
    },
    unknownExtensions,
    customEntries,
    reopenedContext: {
      model,
      thinkingLevel,
      messageRoles,
    },
    nativeV4,
  };
}
