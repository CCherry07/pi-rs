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
import * as C0503Module from "../scenarios/C05-03.mjs";

const { C05_03, projectSelectionPersistence } = C0503Module;
const execFileAsync = promisify(execFile);
const repositoryRoot = fileURLToPath(new URL("../../..", import.meta.url));
const platform = process.platform === "darwin"
  ? "macos"
  : process.platform === "win32"
    ? "windows"
    : "linux";
let rustDriverPromise;

function cell(variantId, endpoint = "rust-standalone") {
  return {
    scenarioId: "C05-03",
    variantId,
    endpoint,
    platform,
    acceptanceKind: "dual",
  };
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

test("C05-03 declares model, thinking, and tool selection persistence variants", () => {
  for (const variantId of [
    "model-selection-persistence",
    "thinking-selection-persistence",
    "tool-selection-persistence",
  ]) {
    const scenario = C05_03.createScenario({ cell: cell(variantId) });
    assert.equal(scenario.mode, "rpc");
    assert.equal(scenario.prepareExport, "prepareSelectionPersistence");
    assert.equal(scenario.projectorExport, "projectSelectionPersistence");
  }
});

test("C05-03 persists and restores model, thinking, and tool selections across reopen", async () => {
  for (const variantId of [
    "model-selection-persistence",
    "thinking-selection-persistence",
    "tool-selection-persistence",
  ]) {
    const sandbox = await createScenarioSandbox({
      root: join(tmpdir(), "pi-c05-03"),
      cellKey: `${variantId}-rust`,
    });
    const registry = new ProcessRegistry();
    try {
      const scenario = C05_03.createScenario({ cell: cell(variantId) });
      const result = await runProductScenario(
        await rustDriver(),
        { ...scenario, prepare: C0503Module[scenario.prepareExport] },
        sandbox,
        registry,
      );
      assert.deepEqual(
        result.outcome,
        { status: "exited", exitCode: 0, signal: null },
        `${variantId}: ${JSON.stringify({ stdout: result.stdout, stderr: result.stderr })}`,
      );
      const projected = await projectSelectionPersistence(result);
      assert.equal(projected.succeeded, true, `${variantId}: ${JSON.stringify(projected, null, 2)}`);
      if (variantId === "model-selection-persistence") {
        assert.equal(projected.reopened.modelId, "fixture-model-alt");
        assert.equal(projected.reopened.requestedModelId, "fixture-model-alt");
      } else if (variantId === "thinking-selection-persistence") {
        assert.equal(projected.reopened.thinkingLevel, "high");
      } else {
        assert.deepEqual(projected.reopened.toolNames, ["grep", "read"]);
      }
    } finally {
      await registry.closeAll(`C05-03 ${variantId} complete`).catch(() => {});
      await sandbox.dispose();
    }
  }
});
