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
import { createRustNodeDriver } from "../drivers/rust-node.mjs";
import { createRustStandaloneDriver } from "../drivers/rust-standalone.mjs";
import { createScenarioSandbox } from "../drivers/sandbox.mjs";
import * as C0701Module from "../scenarios/C07-01.mjs";

const { C07_01, projectExtensionLoadHooks } = C0701Module;
const execFileAsync = promisify(execFile);
const repositoryRoot = fileURLToPath(new URL("../../..", import.meta.url));
const platform = process.platform === "darwin"
  ? "macos"
  : process.platform === "win32"
    ? "windows"
    : "linux";
let rustDriverPromise;
let rustNodeDriverPromise;

const NODE_VARIANTS = [
  "extension-load",
  "tool-hook",
  "command-hook",
  "agent-hook",
  "session-hook",
];

const STANDALONE_VARIANTS = [
  "standalone-native-operation",
  "standalone-js-rejection",
];

function cell(variantId, endpoint, acceptanceKind = "dual") {
  return {
    scenarioId: "C07-01",
    variantId,
    endpoint,
    platform,
    acceptanceKind,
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

async function rustNodeDriver() {
  rustNodeDriverPromise ??= (async () => {
    const nodeCliPath = await realpath(join(repositoryRoot, "packages", "pi", "dist", "bin", "pi.js"));
    const bindingName = process.platform === "darwin"
      ? `pi-napi.darwin-${process.arch}.node`
      : process.platform === "win32"
        ? `pi-napi.win32-${process.arch}-msvc.node`
        : `pi-napi.linux-${process.arch}-gnu.node`;
    const nativeBindingPath = await realpath(join(repositoryRoot, "packages", "pi", bindingName));
    return createRustNodeDriver({
      repositoryRoot,
      nodeCli: { path: nodeCliPath, sha256: await sha256File(nodeCliPath) },
      nativeBinding: { path: nativeBindingPath, sha256: await sha256File(nativeBindingPath) },
    });
  })();
  return rustNodeDriverPromise;
}

test("C07-01 declares all seven extension load, hook, and standalone boundary variants", () => {
  for (const variantId of NODE_VARIANTS) {
    const scenario = C07_01.createScenario({ cell: cell(variantId, "rust-node") });
    assert.equal(scenario.mode, "rpc");
    assert.equal(scenario.prepareExport, "prepareExtensionLoadHooks");
    assert.equal(scenario.projectorExport, "projectExtensionLoadHooks");
  }
  for (const variantId of STANDALONE_VARIANTS) {
    const scenario = C07_01.createScenario({
      cell: cell(variantId, "rust-standalone", "product-divergence"),
    });
    assert.equal(scenario.mode, "print");
  }
});

test("C07-01 loads JS/TS extensions and executes tool, command, agent, and session hooks on rust-node", async () => {
  for (const variantId of NODE_VARIANTS) {
    const sandbox = await createScenarioSandbox({
      root: join(tmpdir(), "pi-c07-01"),
      cellKey: `${variantId}-rust-node`,
    });
    const registry = new ProcessRegistry();
    try {
      const scenario = C07_01.createScenario({ cell: cell(variantId, "rust-node") });
      const result = await runProductScenario(
        await rustNodeDriver(),
        { ...scenario, prepare: C0701Module[scenario.prepareExport] },
        sandbox,
        registry,
      );
      assert.deepEqual(
        result.outcome,
        { status: "exited", exitCode: 0, signal: null },
        `${variantId}: ${JSON.stringify({ stdout: result.stdout, stderr: result.stderr })}`,
      );
      const projected = await projectExtensionLoadHooks(result);
      assert.equal(projected.succeeded, true, `${variantId}: ${JSON.stringify(projected, null, 2)}`);

      if (variantId === "extension-load") {
        assert.equal(projected.hasExtensionCommand, true);
        assert.equal(projected.hasExtensionToolInRequest, true);
      } else if (variantId === "tool-hook") {
        assert.equal(projected.toolExecuted, true);
        assert.equal(projected.toolResultSentToProvider, true);
      } else if (variantId === "command-hook") {
        assert.equal(projected.commandExecutedWithArg, true);
      } else if (variantId === "agent-hook") {
        assert.deepEqual(projected.agentHookOrder, [
          "before_agent_start",
          "agent_start",
          "agent_end",
        ]);
      } else if (variantId === "session-hook") {
        assert.equal(projected.sessionStartFired, true);
        assert.equal(projected.sessionShutdownFired, true);
        assert.equal(projected.sessionStartBeforeAgent, true);
      }
    } finally {
      await registry.closeAll(`C07-01 ${variantId} complete`).catch(() => {});
      await sandbox.dispose();
    }
  }
});

test("C07-01 preserves standalone native operation and rejects JS extensions with actionable guidance", async () => {
  for (const variantId of STANDALONE_VARIANTS) {
    const sandbox = await createScenarioSandbox({
      root: join(tmpdir(), "pi-c07-01"),
      cellKey: `${variantId}-rust-standalone`,
    });
    const registry = new ProcessRegistry();
    try {
      const scenario = C07_01.createScenario({
        cell: cell(variantId, "rust-standalone", "product-divergence"),
      });
      const result = await runProductScenario(
        await rustDriver(),
        { ...scenario, prepare: C0701Module[scenario.prepareExport] },
        sandbox,
        registry,
      );
      const projected = await projectExtensionLoadHooks(result);
      if (variantId === "standalone-native-operation") {
        assert.equal(projected.succeeded, true);
        assert.equal(projected.requestCount, 1);
      } else {
        assert.equal(projected.succeeded, false);
        assert.equal(projected.requestCount, 0);
        assert.equal(projected.mentionsNodeHostGuidance, true);
      }
    } finally {
      await registry.closeAll(`C07-01 ${variantId} complete`).catch(() => {});
      await sandbox.dispose();
    }
  }
});
