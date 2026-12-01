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
import * as C0101Module from "../scenarios/C01-01.mjs";
import * as C0102Module from "../scenarios/C01-02.mjs";
import * as C0103Module from "../scenarios/C01-03.mjs";
import * as C0104Module from "../scenarios/C01-04.mjs";

const { C01_01, projectCleanLaunch } = C0101Module;
const { C01_02, projectTrustedProject } = C0102Module;
const { C01_03, projectUntrustedProject } = C0103Module;
const { C01_04, projectLaunchFlags } = C0104Module;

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

test("C01-01..04 declare all 10 manifest launch, trust, and config variants", () => {
  const c01 = C01_01.createScenario({ cell: cell("C01-01", "clean-isolated-launch") });
  assert.equal(c01.mode, "rpc");
  assert.equal(c01.projectorExport, "projectCleanLaunch");

  for (const variantId of ["trusted-project-precedence", "remembered-trust"]) {
    const scenario = C01_02.createScenario({ cell: cell("C01-02", variantId) });
    assert.equal(scenario.mode, "rpc");
    assert.equal(scenario.projectorExport, "projectTrustedProject");
  }

  for (const variantId of ["rejected-project-isolation", "untrusted-project-isolation"]) {
    const scenario = C01_03.createScenario({ cell: cell("C01-03", variantId) });
    assert.equal(scenario.mode, "rpc");
    assert.equal(scenario.projectorExport, "projectUntrustedProject");
  }

  for (const variantId of [
    "no-extensions",
    "no-mcp",
    "no-tools",
    "offline",
    "malformed-optional-config",
  ]) {
    const scenario = C01_04.createScenario({ cell: cell("C01-04", variantId) });
    assert.equal(scenario.mode, "rpc");
    assert.equal(scenario.projectorExport, "projectLaunchFlags");
  }
});

test("C01-01 runs clean isolated launch through the real Rust product", async () => {
  const sandbox = await createScenarioSandbox({
    root: join(tmpdir(), "pi-c01"),
    cellKey: "C01-01-rust",
  });
  const registry = new ProcessRegistry();
  try {
    const scenario = C01_01.createScenario({ cell: cell("C01-01", "clean-isolated-launch") });
    const result = await runProductScenario(
      await rustDriver(),
      { ...scenario, prepare: C0101Module[scenario.prepareExport] },
      sandbox,
      registry,
    );
    assert.deepEqual(
      result.outcome,
      { status: "exited", exitCode: 0, signal: null },
      JSON.stringify({ stdout: result.stdout, stderr: result.stderr }),
    );
    const projected = await projectCleanLaunch(result);
    assert.equal(projected.succeeded, true, JSON.stringify(projected, null, 2));
    assert.equal(projected.modelId, "fixture-model");
    assert.equal(projected.providerRequestCount, 1);
  } finally {
    await registry.closeAll("C01-01 complete").catch(() => {});
    await sandbox.dispose();
  }
});

test("C01-02 runs trusted-project precedence and remembered nearest-ancestor trust", async () => {
  for (const variantId of ["trusted-project-precedence", "remembered-trust"]) {
    const sandbox = await createScenarioSandbox({
      root: join(tmpdir(), "pi-c01"),
      cellKey: `C01-02-${variantId}-rust`,
    });
    const registry = new ProcessRegistry();
    try {
      const scenario = C01_02.createScenario({ cell: cell("C01-02", variantId) });
      const result = await runProductScenario(
        await rustDriver(),
        { ...scenario, prepare: C0102Module[scenario.prepareExport] },
        sandbox,
        registry,
      );
      assert.deepEqual(
        result.outcome,
        { status: "exited", exitCode: 0, signal: null },
        `${variantId}: ${JSON.stringify({ stdout: result.stdout, stderr: result.stderr })}`,
      );
      const projected = await projectTrustedProject(result);
      assert.equal(projected.succeeded, true, `${variantId}: ${JSON.stringify(projected, null, 2)}`);
      assert.equal(projected.projectSkillLoaded, true);
      assert.equal(projected.globalSkillLoaded, true);
      assert.equal(projected.activeModelId, "project-model");
    } finally {
      await registry.closeAll(`C01-02 ${variantId} complete`).catch(() => {});
      await sandbox.dispose();
    }
  }
});

test("C01-03 keeps rejected and untrusted project .pi resources isolated while preserving AGENTS.md", async () => {
  for (const variantId of ["rejected-project-isolation", "untrusted-project-isolation"]) {
    const sandbox = await createScenarioSandbox({
      root: join(tmpdir(), "pi-c01"),
      cellKey: `C01-03-${variantId}-rust`,
    });
    const registry = new ProcessRegistry();
    try {
      const scenario = C01_03.createScenario({ cell: cell("C01-03", variantId) });
      const result = await runProductScenario(
        await rustDriver(),
        { ...scenario, prepare: C0103Module[scenario.prepareExport] },
        sandbox,
        registry,
      );
      assert.deepEqual(
        result.outcome,
        { status: "exited", exitCode: 0, signal: null },
        `${variantId}: ${JSON.stringify({ stdout: result.stdout, stderr: result.stderr })}`,
      );
      const projected = await projectUntrustedProject(result);
      assert.equal(projected.succeeded, true, `${variantId}: ${JSON.stringify(projected, null, 2)}`);
      assert.equal(projected.projectSkillLoaded, false);
      assert.equal(projected.globalSkillLoaded, true);
      assert.equal(projected.activeModelId, "global-model");
      assert.equal(projected.agentsContextPresent, true);
    } finally {
      await registry.closeAll(`C01-03 ${variantId} complete`).catch(() => {});
      await sandbox.dispose();
    }
  }
});

test("C01-04 enforces distinct disable flags, offline launch, and malformed optional config recovery", async () => {
  for (const variantId of [
    "no-extensions",
    "no-mcp",
    "no-tools",
    "offline",
    "malformed-optional-config",
  ]) {
    const sandbox = await createScenarioSandbox({
      root: join(tmpdir(), "pi-c01"),
      cellKey: `C01-04-${variantId}-rust`,
    });
    const registry = new ProcessRegistry();
    try {
      const scenario = C01_04.createScenario({ cell: cell("C01-04", variantId) });
      const result = await runProductScenario(
        await rustDriver(),
        { ...scenario, prepare: C0104Module[scenario.prepareExport] },
        sandbox,
        registry,
      );
      assert.deepEqual(
        result.outcome,
        { status: "exited", exitCode: 0, signal: null },
        `${variantId}: ${JSON.stringify({ stdout: result.stdout, stderr: result.stderr })}`,
      );
      const projected = await projectLaunchFlags(result);
      assert.equal(projected.succeeded, true, `${variantId}: ${JSON.stringify(projected, null, 2)}`);
      if (variantId === "no-tools") {
        assert.equal(projected.providerToolCount, 0);
      } else {
        assert.ok(projected.providerToolCount > 0);
      }
    } finally {
      await registry.closeAll(`C01-04 ${variantId} complete`).catch(() => {});
      await sandbox.dispose();
    }
  }
});
