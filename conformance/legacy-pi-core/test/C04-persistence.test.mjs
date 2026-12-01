import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { realpath } from "node:fs/promises";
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
import {
  materializePersistenceHistory,
  projectSessionDocument,
} from "../fixtures/session-history.mjs";
import * as C0401Module from "../scenarios/C04-01.mjs";
import * as C0402Module from "../scenarios/C04-02.mjs";
import * as C0403Module from "../scenarios/C04-03.mjs";

const { C04_01, inspectLazyMaterializationDocument, projectLazyMaterialization } = C0401Module;
const { C04_02, inspectInterruptedRepairDocument, projectInterruptedRepair } = C0402Module;
const { C04_03, inspectNativeReopenDocument, projectNativeReopen } = C0403Module;

const execFileAsync = promisify(execFile);
const repositoryRoot = fileURLToPath(new URL("../../..", import.meta.url));
const platform = process.platform === "darwin"
  ? "macos"
  : process.platform === "win32"
    ? "windows"
    : "linux";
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

test("C04-01..03 declare every persistence and repair variant with expected contracts", () => {
  const lazy = C04_01.createScenario({ cell: cell("C04-01", "lazy-materialization") });
  assert.equal(lazy.mode, "rpc");
  assert.equal(lazy.projectorExport, "projectLazyMaterialization");
  assert.deepEqual(lazy.normalizers, ["temp-paths", "generated-uuids", "timestamps"]);

  for (const variantId of ["interrupted-assistant-repair", "interrupted-tool-pair-repair"]) {
    const repair = C04_02.createScenario({ cell: cell("C04-02", variantId) });
    assert.equal(repair.mode, "rpc");
    assert.equal(repair.projectorExport, "projectInterruptedRepair");
    assert.deepEqual(repair.normalizers, ["temp-paths", "generated-uuids", "timestamps"]);
  }

  const reopen = C04_03.createScenario({ cell: cell("C04-03", "native-v4-reopen") });
  assert.equal(reopen.mode, "rpc");
  assert.equal(reopen.projectorExport, "projectNativeReopen");
  assert.deepEqual(reopen.normalizers, ["temp-paths", "generated-uuids", "timestamps"]);
});

test("session-history projector preserves unknown wire fields, pairing, lanes, and sequence", async () => {
  const sandbox = await createScenarioSandbox({
    root: join(tmpdir(), "pi-c04-persistence-projector"),
    cellKey: "projector-unit",
  });
  try {
    const v4Path = join(sandbox.cwd, "reopen-v4.jsonl");
    await materializePersistenceHistory({
      endpoint: "rust-standalone",
      scenarioId: "C04-03",
      variant: "native-v4-reopen",
      cwd: sandbox.cwd,
      path: v4Path,
    });
    const projected = await projectSessionDocument(v4Path);
    assert.equal(projected.exists, true);
    assert.equal(projected.format, "pi-rs-v4");
    assert.equal(projected.headerVersion, 4);
    assert.deepEqual(projected.nativeV4.lanes, ["main"]);
    assert.equal(projected.nativeV4.strictlyIncreasingSequence, true);
    assert.equal(projected.nativeV4.maxSequence, 5);
    assert.equal(projected.nativeV4.nextSequence, 6);
    assert.deepEqual(projected.unknownExtensions, [
      {
        entryId: "seed-assistant",
        fields: { futureExtension: { schema: "vnext", keep: true } },
      },
    ]);
    assert.equal(projected.pairing.danglingToolCallIds.length, 0);

    const danglingPath = join(sandbox.cwd, "dangling-v4.jsonl");
    await materializePersistenceHistory({
      endpoint: "rust-standalone",
      scenarioId: "C04-02",
      variant: "interrupted-tool-pair-repair",
      cwd: sandbox.cwd,
      path: danglingPath,
    });
    const dangling = await projectSessionDocument(danglingPath);
    assert.deepEqual(dangling.pairing.toolCallIds, ["dangling-call-1"]);
    assert.deepEqual(dangling.pairing.danglingToolCallIds, ["dangling-call-1"]);
  } finally {
    await sandbox.dispose();
  }
});

test("C04-01 keeps quit-before-response and shell-only unsaved and materializes on first assistant response", async () => {
  const sandbox = await createScenarioSandbox({
    root: join(tmpdir(), "pi-c04-persistence"),
    cellKey: "C04-01-rust",
  });
  const registry = new ProcessRegistry();
  try {
    const scenario = withPrepare(
      C04_01.createScenario({ cell: cell("C04-01", "lazy-materialization") }),
      C0401Module,
    );
    const result = await runProductScenario(await rustDriver(), scenario, sandbox, registry);
    assert.deepEqual(
      result.outcome,
      { status: "exited", exitCode: 0, signal: null },
      JSON.stringify({ stdout: result.stdout, stderr: result.stderr }),
    );
    const projected = await projectLazyMaterialization(result);
    assert.equal(projected.succeeded, true, JSON.stringify(projected, null, 2));
    assert.equal(projected.quitBeforeResponse.materialized, false);
    assert.equal(projected.shellOnly.materialized, false);
    assert.equal(projected.shellOnly.commandSucceeded, true);
    assert.equal(projected.firstResponse.materializedBeforePrompt, false);
    assert.equal(projected.firstResponse.materializedBeforeAssistantEnd, false);
    assert.equal(projected.firstResponse.materializedAfterAssistantEnd, true);
    const v4Doc = await inspectLazyMaterializationDocument("rust-standalone");
    assert.equal(v4Doc.nativeV4.headerVersion, 4);
    assert.equal(v4Doc.nativeV4.strictlyIncreasingSequence, true);
    assert.ok(v4Doc.nativeV4.lanes.includes("main"));
    assert.ok(v4Doc.rawLineCount >= 3);
  } finally {
    await registry.closeAll("C04-01 test complete").catch(() => {});
    await sandbox.dispose();
  }
});

test("C04-02 repairs interrupted assistant turns and dangling tool pairs and persists live tool pairs before continuation", async () => {
  for (const variantId of ["interrupted-assistant-repair", "interrupted-tool-pair-repair"]) {
    const sandbox = await createScenarioSandbox({
      root: join(tmpdir(), "pi-c04-persistence"),
      cellKey: `C04-02-${variantId}-rust`,
    });
    const registry = new ProcessRegistry();
    try {
      const scenario = withPrepare(
        C04_02.createScenario({ cell: cell("C04-02", variantId) }),
        C0402Module,
      );
      const result = await runProductScenario(await rustDriver(), scenario, sandbox, registry);
      assert.deepEqual(
        result.outcome,
        { status: "exited", exitCode: 0, signal: null },
        `${variantId}: ${JSON.stringify({ stdout: result.stdout, stderr: result.stderr })}`,
      );
      const projected = await projectInterruptedRepair(result);
      assert.equal(projected.succeeded, true, `${variantId}: ${JSON.stringify(projected, null, 2)}`);
      assert.equal(projected.provider.danglingToolCallsInRequests, false);
      if (variantId === "interrupted-assistant-repair") {
        assert.equal(projected.repaired.interruptedAssistantSkippedFromProvider, true);
        assert.equal(projected.repaired.interruptedAssistantPreservedInHistory, true);
      } else {
        assert.equal(projected.repaired.danglingToolCallRepairedBeforeFollowUp, true);
        assert.equal(projected.liveToolPair.persistedBeforeContinuationRequest, true);
        assert.equal(projected.liveToolPair.continuationIncludedToolResult, true);
      }
      const v4Doc = await inspectInterruptedRepairDocument("rust-standalone", variantId);
      assert.equal(v4Doc.nativeV4.headerVersion, 4);
      assert.equal(v4Doc.nativeV4.strictlyIncreasingSequence, true);
      assert.ok(v4Doc.nativeV4.lanes.includes("main"));
    } finally {
      await registry.closeAll(`C04-02 ${variantId} test complete`).catch(() => {});
      await sandbox.dispose();
    }
  }
});

test("C04-03 directly reopens native v4 history preserving path, entries, model/config, unknown extensions, and next sequence", async () => {
  const sandbox = await createScenarioSandbox({
    root: join(tmpdir(), "pi-c04-persistence"),
    cellKey: "C04-03-rust",
  });
  const registry = new ProcessRegistry();
  try {
    const scenario = withPrepare(
      C04_03.createScenario({ cell: cell("C04-03", "native-v4-reopen") }),
      C0403Module,
    );
    const result = await runProductScenario(await rustDriver(), scenario, sandbox, registry);
    assert.deepEqual(
      result.outcome,
      { status: "exited", exitCode: 0, signal: null },
      JSON.stringify({ stdout: result.stdout, stderr: result.stderr }),
    );
    const projected = await projectNativeReopen(result);
    assert.equal(projected.succeeded, true, JSON.stringify(projected, null, 2));
    assert.equal(projected.reopen.retainedPath, true);
    assert.equal(projected.reopen.restoredModelId, "fixture-model-alt");
    assert.equal(projected.reopen.restoredThinkingLevel, "high");
    assert.equal(projected.reopen.providerUsedRestoredModel, true);
    assert.equal(projected.reopen.unknownExtensionSurvivedEntries, true);
    assert.equal(projected.reopen.unknownExtensionSurvivedDisk, true);
    assert.equal(projected.reopen.customEntrySurvivedDisk, true);
    assert.equal(projected.reopen.appendedContinuation, true);
    const v4Doc = await inspectNativeReopenDocument("rust-standalone");
    assert.equal(v4Doc.nativeV4.headerVersion, 4);
    assert.equal(v4Doc.nativeV4.strictlyIncreasingSequence, true);
    assert.ok(v4Doc.nativeV4.maxSequence > 5);
    assert.equal(v4Doc.nativeV4.sequences[5], 6);
    assert.ok(v4Doc.nativeV4.lanes.includes("main"));
  } finally {
    await registry.closeAll("C04-03 test complete").catch(() => {});
    await sandbox.dispose();
  }
});
