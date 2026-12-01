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
import * as C0501Module from "../scenarios/C05-01.mjs";
import * as C0502Module from "../scenarios/C05-02.mjs";

const { C05_01, projectModelPriority } = C0501Module;
const { C05_02, projectModelRouting } = C0502Module;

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

test("C05-01 and C05-02 declare every manifest model-priority and routing variant", () => {
  for (const variantId of [
    "explicit-request",
    "restorable-session",
    "catalog-default",
    "runtime-fallback",
  ]) {
    const scenario = C05_01.createScenario({ cell: cell("C05-01", variantId) });
    assert.equal(scenario.mode, "rpc");
    assert.equal(scenario.projectorExport, "projectModelPriority");
  }

  for (const variantId of [
    "models-json-custom-routing",
    "environment-fake-credentials",
    "stored-fake-credentials",
  ]) {
    const scenario = C05_02.createScenario({ cell: cell("C05-02", variantId) });
    assert.equal(scenario.mode, "rpc");
    assert.equal(scenario.projectorExport, "projectModelRouting");
  }
});

test("C05-01 enforces all four initial model priority positions through the real Rust product", async () => {
  const expectedModels = {
    "explicit-request": "explicit-model",
    "restorable-session": "session-model",
    "catalog-default": "catalog-default-model",
    "runtime-fallback": "fallback-model",
  };
  for (const [variantId, expectedModel] of Object.entries(expectedModels)) {
    const sandbox = await createScenarioSandbox({
      root: join(tmpdir(), "pi-c05"),
      cellKey: `C05-01-${variantId}-rust`,
    });
    const registry = new ProcessRegistry();
    try {
      const scenario = C05_01.createScenario({ cell: cell("C05-01", variantId) });
      const result = await runProductScenario(
        await rustDriver(),
        { ...scenario, prepare: C0501Module[scenario.prepareExport] },
        sandbox,
        registry,
      );
      assert.deepEqual(
        result.outcome,
        { status: "exited", exitCode: 0, signal: null },
        `${variantId}: ${JSON.stringify({ stdout: result.stdout, stderr: result.stderr })}`,
      );
      const projected = await projectModelPriority(result);
      assert.equal(projected.succeeded, true, `${variantId}: ${JSON.stringify(projected, null, 2)}`);
      assert.equal(projected.requestedModelId, expectedModel);
      assert.equal(projected.stateModelId, expectedModel);
    } finally {
      await registry.closeAll(`C05-01 ${variantId} complete`).catch(() => {});
      await sandbox.dispose();
    }
  }
});

test("C05-02 routes custom models.json URLs/headers and resolves env and stored fake credentials without leakage", async () => {
  for (const variantId of [
    "models-json-custom-routing",
    "environment-fake-credentials",
    "stored-fake-credentials",
  ]) {
    const sandbox = await createScenarioSandbox({
      root: join(tmpdir(), "pi-c05"),
      cellKey: `C05-02-${variantId}-rust`,
    });
    const registry = new ProcessRegistry();
    try {
      const scenario = C05_02.createScenario({ cell: cell("C05-02", variantId) });
      const result = await runProductScenario(
        await rustDriver(),
        { ...scenario, prepare: C0502Module[scenario.prepareExport] },
        sandbox,
        registry,
      );
      assert.deepEqual(
        result.outcome,
        { status: "exited", exitCode: 0, signal: null },
        `${variantId}: ${JSON.stringify({ stdout: result.stdout, stderr: result.stderr })}`,
      );
      const projected = await projectModelRouting(result);
      assert.equal(projected.succeeded, true, `${variantId}: ${JSON.stringify(projected, null, 2)}`);
      assert.equal(projected.credentialLeakedInOutput, false);
    } finally {
      await registry.closeAll(`C05-02 ${variantId} complete`).catch(() => {});
      await sandbox.dispose();
    }
  }
});
