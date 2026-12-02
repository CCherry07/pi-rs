import assert from "node:assert/strict";
import { realpath } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

import { sha256File } from "../drivers/artifacts.mjs";
import { runProductScenario } from "../drivers/product.mjs";
import { ProcessRegistry } from "../drivers/process-registry.mjs";
import { createRustNodeDriver } from "../drivers/rust-node.mjs";
import { createScenarioSandbox } from "../drivers/sandbox.mjs";
import * as C0807Module from "../scenarios/C08-07.mjs";

const { C08_07, projectDynamicMcp } = C0807Module;
const repositoryRoot = fileURLToPath(new URL("../../..", import.meta.url));
const platform = process.platform === "darwin"
  ? "macos"
  : process.platform === "win32"
    ? "windows"
    : "linux";
let rustNodeDriverPromise;

const VARIANTS = [
  "dynamic-registration",
  "configured-precedence",
  "scope-isolation",
  "observer-retirement",
];

function cell(variantId, endpoint = "rust-node") {
  return {
    scenarioId: "C08-07",
    variantId,
    endpoint,
    platform,
    acceptanceKind: "dual",
  };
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

test("C08-07 declares dynamic-registration, configured-precedence, scope-isolation, and observer-retirement variants", () => {
  for (const variantId of VARIANTS) {
    const scenario = C08_07.createScenario({ cell: cell(variantId) });
    assert.equal(scenario.mode, "rpc");
    assert.equal(scenario.prepareExport, "prepareDynamicMcp");
    assert.equal(scenario.projectorExport, "projectDynamicMcp");
  }
});

test("C08-07 verifies dynamic MCP registration, configured precedence, scope isolation, and observer retirement on rust-node", async () => {
  for (const variantId of VARIANTS) {
    const sandbox = await createScenarioSandbox({
      root: join(tmpdir(), "pi-c08-07"),
      cellKey: `${variantId}-rust-node`,
    });
    const registry = new ProcessRegistry();
    try {
      const scenario = C08_07.createScenario({ cell: cell(variantId) });
      const result = await runProductScenario(
        await rustNodeDriver(),
        { ...scenario, prepare: C0807Module[scenario.prepareExport] },
        sandbox,
        registry,
      );
      assert.deepEqual(
        result.outcome,
        { status: "exited", exitCode: 0, signal: null },
        `${variantId}: ${JSON.stringify({ stdout: result.stdout, stderr: result.stderr })}`,
      );
      const projected = await projectDynamicMcp(result);
      assert.equal(projected.succeeded, true, `${variantId}: ${JSON.stringify(projected, null, 2)}`);

      if (variantId === "dynamic-registration") {
        assert.equal(projected.dynamicToolDeclared, true);
        assert.equal(projected.dynamicToolInvokedOk, true);
        assert.equal(projected.diskMcpJsonCreated, false);
      } else if (variantId === "configured-precedence") {
        assert.equal(projected.diskServerWon, true);
        assert.equal(projected.extServerCalls, 0);
      } else if (variantId === "scope-isolation") {
        assert.equal(projected.lateToolDeclaredBeforeNewSession, true);
        assert.equal(projected.lateToolAbsentAfterNewSession, true);
      } else if (variantId === "observer-retirement") {
        assert.equal(projected.dynamicToolDeclaredBeforeUnregister, true);
        assert.equal(projected.dynamicToolAbsentAfterUnregister, true);
        assert.equal(projected.openStreamsAtExit, 0);
      }
    } finally {
      await registry.closeAll(`C08-07 ${variantId} complete`).catch(() => {});
      await sandbox.dispose();
    }
  }
});
