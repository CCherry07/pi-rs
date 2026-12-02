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
import * as C0704Module from "../scenarios/C07-04.mjs";

const { C07_04, projectExtensionReloadRetirement } = C0704Module;
const repositoryRoot = fileURLToPath(new URL("../../..", import.meta.url));
const platform = process.platform === "darwin"
  ? "macos"
  : process.platform === "win32"
    ? "windows"
    : "linux";
let rustNodeDriverPromise;

const VARIANTS = [
  "reload-success",
  "reload-rollback",
  "stale-context-retirement",
];

function cell(variantId, endpoint = "rust-node") {
  return {
    scenarioId: "C07-04",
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

test("C07-04 declares reload-success, reload-rollback, and stale-context-retirement variants", () => {
  for (const variantId of VARIANTS) {
    const scenario = C07_04.createScenario({ cell: cell(variantId) });
    assert.equal(scenario.mode, "rpc");
    assert.equal(scenario.prepareExport, "prepareExtensionReloadRetirement");
    assert.equal(scenario.projectorExport, "projectExtensionReloadRetirement");
  }
});

test("C07-04 verifies reload swap, invalid-reload rollback, and stale-context retirement on rust-node", async () => {
  for (const variantId of VARIANTS) {
    const sandbox = await createScenarioSandbox({
      root: join(tmpdir(), "pi-c07-04"),
      cellKey: `${variantId}-rust-node`,
    });
    const registry = new ProcessRegistry();
    try {
      const scenario = C07_04.createScenario({ cell: cell(variantId) });
      const result = await runProductScenario(
        await rustNodeDriver(),
        { ...scenario, prepare: C0704Module[scenario.prepareExport] },
        sandbox,
        registry,
      );
      assert.deepEqual(
        result.outcome,
        { status: "exited", exitCode: 0, signal: null },
        `${variantId}: ${JSON.stringify({ stdout: result.stdout, stderr: result.stderr })}`,
      );
      const projected = await projectExtensionReloadRetirement(result);
      assert.equal(projected.succeeded, true, `${variantId}: ${JSON.stringify(projected, null, 2)}`);

      if (variantId === "reload-success") {
        assert.deepEqual(projected.versionsObserved, ["v1", "v2"]);
        assert.equal(projected.hasV2CommandAfterReload, true);
      } else if (variantId === "reload-rollback") {
        assert.equal(projected.reloadFailedObserved, true);
        assert.deepEqual(projected.versionsObserved, ["v1", "v1"]);
      } else if (variantId === "stale-context-retirement") {
        assert.equal(projected.reloadCompleted, true);
        assert.equal(projected.staleContextRejected, true);
        assert.equal(projected.gen2ActiveAfterRetirement, true);
      }
    } finally {
      await registry.closeAll(`C07-04 ${variantId} complete`).catch(() => {});
      await sandbox.dispose();
    }
  }
});
