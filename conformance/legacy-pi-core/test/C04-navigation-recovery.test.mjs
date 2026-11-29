import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { readFile, realpath, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";

import { sha256File } from "../drivers/artifacts.mjs";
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
    throw error;
  } finally {
    await registry.closeAll("C04 navigation/recovery scenario complete").catch(() => {});
  }
}

function interruptedV4Fixture(cwd) {
  const user = {
    role: "user",
    content: "recover interrupted work",
    timestamp: 1,
    futureField: { keep: true },
  };
  return [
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
      timestamp: "2025-01-01T00:00:01.000Z",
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
      timestamp: "2025-01-01T00:00:02.000Z",
      runId: "interrupted-run",
      target: {
        id: "accepted-entry",
        type: "custom",
        customType: "accepted",
        data: { value: true },
      },
    },
  ].map(JSON.stringify).join("\n") + "\n";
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
      const projected = projectNavigation({
        outcome: { status: "exited", exitCode: 0 },
        stdout: `${records.map(JSON.stringify).join("\n")}\n`,
      });
      assert.equal(projected.variant, variantId);
      assert.equal(projected.succeeded, true, JSON.stringify(records));
      if (["new-session", "resume-session", "fork-before-entry", "fork-at-entry"].includes(variantId)) {
        assert.equal(projected.transition.changed, true, JSON.stringify(projected));
        assert.equal(typeof projected.transition.path, "string");
      }
      if (variantId === "new-session") assert.equal(projected.transition.parent, "parent.jsonl");
      if (variantId === "tree-navigation") {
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

test("C04-06 manual compaction and stored branch summaries use the real RPC endpoint", async () => {
  for (const variantId of ["manual-compaction", "branch-summary"]) {
    const scenario = C04_06.createScenario({ cell: cell("C04-06", variantId) });
    const { records, sandbox } = await runInteractiveScenario(
      withPrepare(scenario, RecoveryScenario),
      `recovery-${variantId}`,
    );
    try {
      const projected = projectRecovery({
        outcome: { status: "exited", exitCode: 0 },
        stdout: `${records.map(JSON.stringify).join("\n")}\n`,
      });
      assert.equal(projected.variant, variantId);
      assert.equal(projected.succeeded, true, JSON.stringify(records));
      assert.equal(projected.summary.present, true, JSON.stringify(projected));
      assert.equal(projected.context.unknownExtensionRetained, true);
      assert.equal(projected.context.editedText, "edited context");
      assert.equal(projected.context.totalTokens, variantId === "branch-summary" ? 11 : 9);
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
      const projected = projectRecovery({
        outcome: { status: "exited", exitCode: 0 },
        stdout: `${records.map(JSON.stringify).join("\n")}\n`,
      });
      assert.equal(projected.succeeded, true, JSON.stringify(records));
      assert.deepEqual(
        projected.queue.order,
        ["steer second", "follow third"],
        JSON.stringify(records),
      );
      assert.deepEqual(projected.queue.operationIds, [
        `c04-06:${variantId}:steer`,
        `c04-06:${variantId}:follow`,
      ]);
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
      const projected = projectRecovery({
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
      await writeFile(sessionPath, interruptedV4Fixture(sandbox.cwd));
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

test("C04 projectors reject response-only evidence without terminal product outcome", () => {
  const stdout = `${JSON.stringify({
    type: "response",
    id: "state",
    command: "get_state",
    success: true,
    data: { sessionId: "session", sessionFile: "/session.jsonl" },
  })}\n`;
  assert.equal(projectNavigation({ outcome: { status: "timeout" }, stdout }).succeeded, false);
  assert.equal(projectRecovery({ outcome: { status: "timeout" }, stdout }).succeeded, false);
  assert.equal(projectNavigation({ outcome: { status: "exited", exitCode: 0 }, stdout }).succeeded, false);
  assert.equal(projectRecovery({ outcome: { status: "exited", exitCode: 0 }, stdout }).succeeded, false);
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
  assert.equal(projectNavigation({
    outcome: { status: "exited", exitCode: 0 },
    stdout: incompleteNavigation,
  }).succeeded, false);
  assert.equal(projectRecovery({
    outcome: { status: "exited", exitCode: 0 },
    stdout: incompleteRecovery,
  }).succeeded, false);
  assert.equal(responseForCommand(JSON.parse(`[${stdout.trim()}]`), "get_state").success, true);
  assert.equal(response([], "missing"), undefined);
});
