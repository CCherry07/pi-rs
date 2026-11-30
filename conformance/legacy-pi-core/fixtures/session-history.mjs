import { mkdir, writeFile } from "node:fs/promises";
import { dirname } from "node:path";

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
