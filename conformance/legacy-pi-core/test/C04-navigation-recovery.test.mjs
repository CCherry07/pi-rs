import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { readFile, realpath } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";

import { sha256File } from "../drivers/artifacts.mjs";
import { materializeInterruptedHistory } from "../fixtures/session-history.mjs";
import { runProductScenario } from "../drivers/product.mjs";
import { ProcessRegistry } from "../drivers/process-registry.mjs";
import { createRustStandaloneDriver } from "../drivers/rust-standalone.mjs";
import { createScenarioSandbox } from "../drivers/sandbox.mjs";
import * as NavigationScenario from "../scenarios/C04-05.mjs";
import * as RecoveryScenario from "../scenarios/C04-06.mjs";

const { C04_05, projectNavigation } = NavigationScenario;
const { C04_06, projectRecovery } = RecoveryScenario;

const execFileAsync = promisify(execFile);
const repositoryRoot = fileURLToPath(new URL("../../..", import.meta.url));
const platform = process.platform === "darwin"
  ? "macos"
  : process.platform === "win32"
    ? "windows"
    : "linux";
const navigationVariants = [
  "new-session",
  "resume-session",
  "fork-before-entry",
  "fork-at-entry",
  "tree-navigation",
  "labels",
  "session-naming",
];
const recoveryVariants = [
  "manual-compaction",
  "automatic-compaction",
  "branch-summary",
  "queue-ordering",
  "abort-retains-queued-work",
  "retry-recovery",
];
let rustDriverPromise;

function cell(scenarioId, variantId, endpoint = "rust-standalone") {
  return {
    scenarioId,
    variantId,
    endpoint,
    platform,
    acceptanceKind: "dual",
  };
}

function response(records, id) {
  return records.find((record) => record.type === "response" && record.id === id);
}

function responseForCommand(records, command) {
  return records.find(
    (record) => record.type === "response" && record.command === command,
  );
}

function withPrepare(scenario, module) {
  return { ...scenario, prepare: module[scenario.prepareExport] };
}

async function rustDriver() {
  rustDriverPromise ??= (async () => {
    await execFileAsync("cargo", ["build", "--locked", "-p", "pi-cli"], {
      cwd: repositoryRoot,
    });
    const path = await realpath(join(repositoryRoot, "target", "debug", "pi"));
    return createRustStandaloneDriver({
      repositoryRoot,
      rustCli: { path, sha256: await sha256File(path) },
    });
  })();
  return rustDriverPromise;
}

async function runInteractiveScenario(scenario, key) {
  const sandbox = await createScenarioSandbox({
    root: join(tmpdir(), "pi-c04-navigation-recovery"),
    cellKey: key,
  });
  const registry = new ProcessRegistry();
  try {
    const result = await runProductScenario(
      await rustDriver(),
      scenario,
      sandbox,
      registry,
    );
    assert.deepEqual(
      result.outcome,
      { status: "exited", exitCode: 0, signal: null },
      JSON.stringify({ stdout: result.stdout, stderr: result.stderr }),
    );
    const records = result.stdout
      .trim()
      .split(/\r?\n/u)
      .filter(Boolean)
      .map((line) => JSON.parse(line));
    return { records, sandbox };
  } catch (error) {
    await sandbox.dispose();
    if (error instanceof Error) {
      const cause = error.cause instanceof Error ? `: ${error.cause.message}` : "";
      const output = error.result === undefined
        ? ""
        : `: ${JSON.stringify({ stdout: error.result.stdout, stderr: error.result.stderr })}`;
      error.message = `${key}: ${error.message}${cause}${output}`;
    }
    throw error;
  } finally {
    await registry.closeAll("C04 navigation/recovery scenario complete").catch(() => {});
  }
}

test("C04-05 declares every navigation variant through RPC product surfaces", () => {
  for (const variantId of navigationVariants) {
    const scenario = C04_05.createScenario({ cell: cell("C04-05", variantId) });
    assert.equal(scenario.mode, "rpc");
    assert.equal(scenario.projectorExport, "projectNavigation");
    assert.equal(scenario.regressionReference, "crates/pi-rpc/tests/commands.rs");
    assert.deepEqual(scenario.normalizers, [
      "temp-paths",
      "generated-uuids",
      "timestamps",
    ]);
    assert.match(scenario.prepareExport, /^prepare/u);
  }
});

test("C04-05 passes the sandbox agent directory to the legacy CLI", async () => {
  const sandbox = await createScenarioSandbox({
    root: join(tmpdir(), "pi-c04-native-history"),
    cellKey: "legacy-agent-dir",
  });
  const registry = new ProcessRegistry();
  try {
    const prepared = await NavigationScenario.prepareTreeNavigation({
      sandbox,
      registry,
      cell: cell("C04-05", "tree-navigation", "legacy-node"),
    });
    const agentDirIndex = prepared.arguments.indexOf("--agent-dir");
    assert.notEqual(agentDirIndex, -1);
    assert.equal(prepared.arguments[agentDirIndex + 1], sandbox.agentDir);
  } finally {
    await registry.closeAll("C04 legacy preparation complete").catch(() => {});
    await sandbox.dispose();
  }
});

test("C04-06 passes the sandbox agent directory to the legacy CLI", async () => {
  const sandbox = await createScenarioSandbox({
    root: join(tmpdir(), "pi-c04-native-history"),
    cellKey: "legacy-recovery-agent-dir",
  });
  const registry = new ProcessRegistry();
  try {
    const prepared = await RecoveryScenario.prepareManualCompaction({
      sandbox,
      registry,
      cell: cell("C04-06", "manual-compaction", "legacy-node"),
    });
    const agentDirIndex = prepared.arguments.indexOf("--agent-dir");
    assert.notEqual(agentDirIndex, -1);
    assert.equal(prepared.arguments[agentDirIndex + 1], sandbox.agentDir);
  } finally {
    await registry.closeAll("C04 legacy recovery preparation complete").catch(() => {});
    await sandbox.dispose();
  }
});

test("session-history materializes each endpoint's current native format", async () => {
  const fixture = await import("../fixtures/session-history.mjs");
  const sandbox = await createScenarioSandbox({
    root: join(tmpdir(), "pi-c04-native-history"),
    cellKey: "native-formats",
  });
  try {
    for (const endpoint of ["legacy-node", "rust-standalone", "rust-node"]) {
      const path = join(sandbox.cwd, `${endpoint}.jsonl`);
      const materialized = await fixture.materializeSessionHistory({
        endpoint,
        scenarioId: "C04-05",
        variant: "tree-navigation",
        cwd: sandbox.cwd,
        path,
      });
      const lines = (await readFile(path, "utf8")).trim().split("\n").map(JSON.parse);
      assert.equal(materialized.format, endpoint === "legacy-node" ? "coding-agent-v3" : "pi-rs-v4");
      if (endpoint === "legacy-node") {
        assert.deepEqual(
          { type: lines[0].type, version: lines[0].version },
          { type: "session", version: 3 },
        );
      } else {
        assert.deepEqual(
          { kind: lines[0].kind, version: lines[0].version },
          { kind: "header", version: 4 },
        );
        assert.equal(lines.some((line) => line.type === "session"), false);
      }
    }
  } finally {
    await sandbox.dispose();
  }
});

test("C04-06 declares every compaction queue retry and recovery variant", () => {
  for (const variantId of recoveryVariants) {
    const scenario = C04_06.createScenario({ cell: cell("C04-06", variantId) });
    assert.equal(scenario.mode, "rpc");
    assert.equal(scenario.projectorExport, "projectRecovery");
    assert.equal(scenario.regressionReference, "crates/pi-rpc/tests/commands.rs");
    assert.deepEqual(scenario.normalizers, [
      "temp-paths",
      "generated-uuids",
      "timestamps",
    ]);
    assert.match(scenario.prepareExport, /^prepare/u);
  }
});

test("C04-05 product scenarios expose transition path parent tree label and name semantics", async () => {
  for (const variantId of navigationVariants) {
    const scenario = C04_05.createScenario({ cell: cell("C04-05", variantId) });
    const { records, sandbox } = await runInteractiveScenario(
      withPrepare(scenario, NavigationScenario),
      `navigation-${variantId}`,
    );
    try {
      const projected = await projectNavigation({
        endpoint: "rust-standalone",
        outcome: { status: "exited", exitCode: 0 },
        stdout: `${records.map(JSON.stringify).join("\n")}\n`,
      });
      assert.equal(projected.variant, variantId);
      assert.equal(projected.succeeded, true, JSON.stringify(records));
      if (["new-session", "resume-session", "fork-before-entry", "fork-at-entry"].includes(variantId)) {
        assert.equal(projected.transition.changed, true, JSON.stringify(projected));
        const expectedPath = ["new-session", "fork-before-entry", "fork-at-entry"].includes(variantId)
          ? "<generated-session>.jsonl"
          : `${variantId}.jsonl`;
        assert.equal(projected.transition.path, expectedPath);
      }
      if (variantId === "new-session") assert.equal(projected.transition.parent, "parent.jsonl");
      if (variantId === "fork-before-entry") {
        assert.deepEqual(projected.lane.sourceEntryIds, []);
        assert.equal(projected.lane.activeLeaf, null);
        assert.equal(projected.transition.parent, "source-session");
        assert.equal(projected.transition.reason, "fork");
      }
      if (variantId === "fork-at-entry") {
        assert.deepEqual(projected.lane.sourceEntryIds, [
          "root-user",
          "root-assistant",
          "branch-b-user",
          "branch-b-assistant",
        ]);
        assert.equal(projected.lane.activeLeaf, "branch-b-assistant");
        assert.equal(projected.transition.parent, "source-session");
        assert.equal(projected.transition.reason, "clone");
      }
      if (variantId === "tree-navigation") {
        assert.equal(projected.tree.previousLeaf, "branch-b-assistant");
        assert.equal(projected.lane.activeLeaf, "branch-a-assistant");
        assert.equal(projected.tree.branchCount, 2);
        assert.equal(projected.tree.leafText, "branch b answer");
      }
      if (variantId === "labels") assert.deepEqual(projected.labels, ["bookmark"]);
      if (variantId === "session-naming") assert.equal(projected.name, "release checkpoint");
    } finally {
      await sandbox.dispose();
    }
  }
});

test("C04-05 fork projection rejects extra copied messages and the wrong active leaf", async () => {
  const variantId = "fork-at-entry";
  const scenario = C04_05.createScenario({ cell: cell("C04-05", variantId) });
  const { records, sandbox } = await runInteractiveScenario(
    withPrepare(scenario, NavigationScenario),
    "navigation-fork-at-extra-branch",
  );
  try {
    const entriesResponse = response(records, "c04-05:fork-at-entry:entries");
    entriesResponse.data.entries.push(
      {
        type: "message",
        id: "unexpected-branch-user",
        parentId: "root-assistant",
        message: { role: "user", content: "unexpected branch" },
      },
      {
        type: "message",
        id: "unexpected-branch-assistant",
        parentId: "unexpected-branch-user",
        message: {
          role: "assistant",
          content: [{ type: "text", text: "unexpected answer" }],
        },
      },
    );
    entriesResponse.data.leafId = "unexpected-branch-assistant";
    const projected = await projectNavigation({
      endpoint: "rust-standalone",
      outcome: { status: "exited", exitCode: 0 },
      stdout: `${records.map(JSON.stringify).join("\n")}\n`,
    });
    assert.equal(projected.succeeded, false, JSON.stringify(projected));
  } finally {
    await sandbox.dispose();
  }
});

test("C04-06 manual compaction and generated branch summaries use the real RPC endpoint", async () => {
  for (const variantId of ["manual-compaction", "branch-summary"]) {
    const scenario = C04_06.createScenario({ cell: cell("C04-06", variantId) });
    const { records, sandbox } = await runInteractiveScenario(
      withPrepare(scenario, RecoveryScenario),
      `recovery-${variantId}`,
    );
    try {
      const projected = await projectRecovery({
        endpoint: "rust-standalone",
        outcome: { status: "exited", exitCode: 0 },
        stdout: `${records.map(JSON.stringify).join("\n")}\n`,
      });
      assert.equal(projected.variant, variantId);
      assert.equal(projected.succeeded, true, JSON.stringify(records));
      assert.equal(projected.summary.present, true, JSON.stringify(projected));
      assert.equal(projected.context.unknownExtensionRetained, true);
      assert.equal(projected.context.editedText, "edited context");
      if (variantId === "manual-compaction") assert.equal(projected.context.totalTokens, 9);
      else {
        assert.equal(projected.summary.generated, true);
        assert.ok(projected.context.totalTokens > projected.context.tokensBeforeSummary);
      }
    } finally {
      await sandbox.dispose();
    }
  }
});

test("C04-06 queue order and abort keep durable queued work", async () => {
  for (const variantId of ["queue-ordering", "abort-retains-queued-work"]) {
    const scenario = C04_06.createScenario({ cell: cell("C04-06", variantId) });
    const { records, sandbox } = await runInteractiveScenario(
      withPrepare(scenario, RecoveryScenario),
      `queue-${variantId}`,
    );
    try {
      const projected = await projectRecovery({
        endpoint: "rust-standalone",
        outcome: { status: "exited", exitCode: 0 },
        stdout: `${records.map(JSON.stringify).join("\n")}\n`,
      });
      assert.equal(projected.succeeded, true, JSON.stringify(records));
      assert.deepEqual(
        projected.queue.order,
        ["steer second", "follow third"],
        JSON.stringify(records),
      );
      assert.deepEqual(projected.queue.accepted, ["steer", "follow-up"]);
      assert.equal(projected.queue.disposition, variantId === "queue-ordering" ? "delivered" : "retained");
      assert.equal(projected.queue.exactlyOnce, variantId === "queue-ordering");
      if (variantId === "abort-retains-queued-work") {
        assert.equal(projected.abort.aborted, true);
        assert.equal(projected.abort.retained, true);
      }
    } finally {
      await sandbox.dispose();
    }
  }
});

test("C04-06 abort-retained queue reopens with distinct durable identities", async () => {
  const variantId = "abort-retains-queued-work";
  const scenario = C04_06.createScenario({ cell: cell("C04-06", variantId) });
  const { records, sandbox } = await runInteractiveScenario(
    withPrepare(scenario, RecoveryScenario),
    "queue-abort-reopen",
  );
  try {
    const state = response(records, `c04-06:${variantId}:state`);
    assert.equal(state.success, true, JSON.stringify(records));
    assert.equal(state.data.pendingMessageCount, 2);
    assert.equal(typeof state.data.sessionFile, "string");
    assert.notEqual(state.data.sessionFile.length, 0);

    const stored = (await readFile(state.data.sessionFile, "utf8"))
      .trim()
      .split("\n")
      .map((line) => JSON.parse(line));
    const cancelledIds = new Set(
      stored
        .filter((record) => record.type === "queue_cancelled")
        .map((record) => record.entryId),
    );
    const materializedIds = new Set(
      stored
        .filter((record) => record.kind === "entry")
        .map((record) => record.id),
    );
    const pendingRecords = stored.filter(
      (record) => record.type === "queue_enqueued" &&
        !cancelledIds.has(record.target.id) &&
        !materializedIds.has(record.target.id),
    );
    assert.deepEqual(pendingRecords.map((record) => record.queue), ["nextRun", "nextRun"]);
    assert.deepEqual(
      pendingRecords.map((record) => record.target.message.content[0].text),
      ["steer second", "follow third"],
    );
    assert.equal(pendingRecords.every((record) => record.target.id.length > 0), true);
    assert.equal(new Set(pendingRecords.map((record) => record.target.id)).size, 2);
    const originalRecords = stored.filter(
      (record) => record.type === "queue_enqueued" && ["steer", "followUp"].includes(record.queue),
    );
    assert.equal(originalRecords.length, 2);
    assert.deepEqual(
      originalRecords.map((record) => cancelledIds.has(record.target.id)),
      [true, true],
    );
    assert.equal(
      pendingRecords.every((record) => !cancelledIds.has(record.target.id) && !materializedIds.has(record.target.id)),
      true,
    );

    const registry = new ProcessRegistry();
    try {
      const reopened = await runProductScenario(
        await rustDriver(),
        {
          cell: cell("C04-06", variantId),
          mode: "rpc",
          arguments: [],
          environment: {},
          prepare: async ({ sandbox: preparedSandbox }) => ({
            arguments: [
              "--session-dir",
              preparedSandbox.sessionDir,
              "--session",
              state.data.sessionFile,
            ],
            rpcSteps: [
              {
                send: { type: "get_state", id: "abort-reopen-before" },
                waitFor: {
                  type: "response",
                  id: "abort-reopen-before",
                  command: "get_state",
                  success: true,
                },
              },
              {
                send: { type: "clear_queue", id: "abort-reopen-clear" },
                waitFor: {
                  type: "response",
                  id: "abort-reopen-clear",
                  command: "clear_queue",
                  success: true,
                },
              },
              {
                send: { type: "get_state", id: "abort-reopen-after" },
                waitFor: {
                  type: "response",
                  id: "abort-reopen-after",
                  command: "get_state",
                  success: true,
                },
              },
            ],
          }),
        },
        sandbox,
        registry,
      );
      assert.deepEqual(
        reopened.outcome,
        { status: "exited", exitCode: 0, signal: null },
        JSON.stringify({ stdout: reopened.stdout, stderr: reopened.stderr }),
      );
      const reopenedRecords = reopened.stdout
        .trim()
        .split(/\r?\n/u)
        .filter(Boolean)
        .map((line) => JSON.parse(line));
      assert.equal(response(reopenedRecords, "abort-reopen-before").data.pendingMessageCount, 2);
      assert.deepEqual(
        response(reopenedRecords, "abort-reopen-clear").data,
        { steering: [], followUp: ["steer second", "follow third"] },
        JSON.stringify(reopenedRecords),
      );
      assert.equal(response(reopenedRecords, "abort-reopen-after").data.pendingMessageCount, 0);
    } finally {
      await registry.closeAll("C04 abort reopen complete").catch(() => {});
    }
  } finally {
    await sandbox.dispose();
  }
});

test("C04-06 automatic compaction and retry recover through the provider-facing product loop", async () => {
  for (const variantId of ["automatic-compaction", "retry-recovery"]) {
    const scenario = C04_06.createScenario({ cell: cell("C04-06", variantId) });
    const { records, sandbox } = await runInteractiveScenario(
      withPrepare(scenario, RecoveryScenario),
      `provider-${variantId}`,
    );
    try {
      const projected = await projectRecovery({
        endpoint: "rust-standalone",
        outcome: { status: "exited", exitCode: 0 },
        stdout: `${records.map(JSON.stringify).join("\n")}\n`,
      });
      assert.equal(projected.succeeded, true, JSON.stringify(records));
      if (variantId === "automatic-compaction") assert.equal(projected.summary.automatic, true);
      if (variantId === "retry-recovery") {
        assert.equal(projected.retry.attempts, 1);
        assert.equal(projected.retry.recovered, true);
      }
    } finally {
      await sandbox.dispose();
    }
  }
});

test("C04-06 startup reduces an interrupted v4 operation through the real product", async () => {
  let sessionPath;
  const scenario = {
    cell: cell("C04-06", "retry-recovery"),
    mode: "rpc",
    arguments: [],
    environment: {},
    prepare: async ({ sandbox }) => {
      sessionPath = join(sandbox.sessionDir, "interrupted.jsonl");
      await materializeInterruptedHistory({ cwd: sandbox.cwd, path: sessionPath });
      return {
        arguments: ["--session", sessionPath],
        stdin: [
          JSON.stringify({ type: "get_state", id: "interrupted-state" }),
          JSON.stringify({ type: "get_entries", id: "interrupted-entries" }),
          "",
        ].join("\n"),
      };
    },
  };
  const { records, sandbox } = await runInteractiveScenario(
    scenario,
    "interrupted-v4-recovery",
  );
  try {
    assert.equal(response(records, "interrupted-state").data.pendingMessageCount, 1);
    const entries = response(records, "interrupted-entries").data.entries;
    assert.equal(entries.filter((entry) => entry.id === "accepted-entry").length, 1);
    const stored = (await readFile(sessionPath, "utf8"))
      .trim()
      .split("\n")
      .map((line) => JSON.parse(line));
    const finishes = stored.filter(
      (record) => record.type === "operation_finished" &&
        record.runId === "interrupted-run" &&
        record.outcome === "aborted" &&
        record.error?.code === "interrupted",
    );
    assert.equal(finishes.length, 1);
  } finally {
    await sandbox.dispose();
  }
});

test("C04-05 projects legacy metadata leaves through their message parents", async () => {
  const messageNode = (id, text, children = []) => ({
    entry: {
      type: "message",
      id,
      parentId: null,
      message: { role: "assistant", content: [{ type: "text", text }] },
    },
    children,
  });
  const branchA = messageNode("branch-a-user", "branch a", [
    messageNode("branch-a-assistant", "branch a answer"),
  ]);
  const branchB = messageNode("branch-b-user", "branch b", [{
    ...messageNode("branch-b-assistant", "branch b answer"),
    children: [{
      entry: {
        type: "thinking_level_change",
        id: "legacy-thinking",
        parentId: "branch-b-assistant",
      },
      children: [],
    }],
  }]);
  const tree = [messageNode("root-user", "root question", [{
    ...messageNode("root-assistant", "root answer"),
    children: [branchA, branchB],
  }])];
  const records = [
    { type: "response", id: "c04-05:tree-navigation:resume", command: "switch_session", success: true },
    {
      type: "response",
      id: "c04-05:tree-navigation:tree-before",
      command: "get_tree",
      success: true,
      data: { tree, leafId: "legacy-thinking" },
    },
    { type: "response", id: "c04-05:tree-navigation:navigate", command: "prompt", success: true },
    {
      type: "response",
      id: "c04-05:tree-navigation:tree",
      command: "get_tree",
      success: true,
      data: { tree, leafId: "branch-a-assistant" },
    },
    {
      type: "response",
      id: "c04-05:tree-navigation:entries",
      command: "get_entries",
      success: true,
      data: {
        entries: [
          tree[0].entry,
          tree[0].children[0].entry,
          branchA.entry,
          branchA.children[0].entry,
          branchB.entry,
          branchB.children[0].entry,
        ],
        leafId: "branch-a-assistant",
      },
    },
  ];
  const projected = await projectNavigation({
    outcome: { status: "exited", exitCode: 0 },
    stdout: `${records.map(JSON.stringify).join("\n")}\n`,
  });
  assert.equal(projected.succeeded, true);
  assert.equal(projected.tree.previousLeaf, "branch-b-assistant");
  assert.equal(projected.lane.activeLeaf, "branch-a-assistant");
});

test("C04 projectors reject response-only evidence without terminal product outcome", async () => {
  const stdout = `${JSON.stringify({
    type: "response",
    id: "state",
    command: "get_state",
    success: true,
    data: { sessionId: "session", sessionFile: "/session.jsonl" },
  })}\n`;
  assert.equal((await projectNavigation({ outcome: { status: "timeout" }, stdout })).succeeded, false);
  assert.equal((await projectRecovery({ outcome: { status: "timeout" }, stdout })).succeeded, false);
  assert.equal((await projectNavigation({ outcome: { status: "exited", exitCode: 0 }, stdout })).succeeded, false);
  assert.equal((await projectRecovery({ outcome: { status: "exited", exitCode: 0 }, stdout })).succeeded, false);
  const incompleteNavigation = `${JSON.stringify({
    type: "response",
    id: "c04-05:new-session:before",
    command: "get_state",
    success: true,
    data: { sessionId: "before", sessionFile: "/before.jsonl" },
  })}\n`;
  const incompleteRecovery = `${JSON.stringify({
    type: "response",
    id: "c04-06:manual-compaction:resume",
    command: "switch_session",
    success: true,
    data: { cancelled: false },
  })}\n`;
  assert.equal((await projectNavigation({
    outcome: { status: "exited", exitCode: 0 },
    stdout: incompleteNavigation,
  })).succeeded, false);
  assert.equal((await projectRecovery({
    outcome: { status: "exited", exitCode: 0 },
    stdout: incompleteRecovery,
  })).succeeded, false);
  assert.equal(responseForCommand(JSON.parse(`[${stdout.trim()}]`), "get_state").success, true);
  assert.equal(response([], "missing"), undefined);
});
