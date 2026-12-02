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
import * as C0705Module from "../scenarios/C07-05.mjs";

const { C07_05, projectExtensionExitCleanup, SECRET_MARKER } = C0705Module;
const repositoryRoot = fileURLToPath(new URL("../../..", import.meta.url));
const platform = process.platform === "darwin"
  ? "macos"
  : process.platform === "win32"
    ? "windows"
    : "linux";
let rustNodeDriverPromise;

const VARIANTS = [
  "rpc-eof-callback-cleanup",
  "process-exit-callback-cleanup",
  "secret-safe-diagnostics",
];

function cell(variantId, endpoint = "rust-node") {
  return {
    scenarioId: "C07-05",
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

test("C07-05 declares RPC EOF cleanup, process exit cleanup, and secret-safe diagnostics variants", () => {
  for (const variantId of VARIANTS) {
    const scenario = C07_05.createScenario({ cell: cell(variantId) });
    assert.equal(scenario.mode, "rpc");
    assert.equal(scenario.prepareExport, "prepareExtensionExitCleanup");
    assert.equal(scenario.projectorExport, "projectExtensionExitCleanup");
  }
});

test("C07-05 cleans up held callbacks on RPC EOF / process exit and redacts secret markers on rust-node", async () => {
  for (const variantId of VARIANTS) {
    const sandbox = await createScenarioSandbox({
      root: join(tmpdir(), "pi-c07-05"),
      cellKey: `${variantId}-rust-node`,
    });
    const registry = new ProcessRegistry();
    try {
      const scenario = C07_05.createScenario({ cell: cell(variantId) });
      const result = await runProductScenario(
        await rustNodeDriver(),
        { ...scenario, prepare: C0705Module[scenario.prepareExport] },
        sandbox,
        registry,
      );
      const projected = await projectExtensionExitCleanup(result);
      assert.equal(projected.timedOut, false, `${variantId}: process timed out`);
      assert.equal(projected.secretMarkerLeaked, false, `${variantId}: leaked ${SECRET_MARKER}`);

      if (variantId === "rpc-eof-callback-cleanup") {
        assert.equal(projected.callbackEnteredBeforeShutdown, true);
        assert.equal(projected.terminatedCleanly, true);
      } else if (variantId === "process-exit-callback-cleanup") {
        assert.equal(projected.callbackEnteredBeforeShutdown, true);
        assert.equal(projected.terminatedCleanly, true);
      } else if (variantId === "secret-safe-diagnostics") {
        assert.equal(projected.succeeded, true);
        assert.equal(projected.secretMarkerLeaked, false);
      }
    } finally {
      await registry.closeAll(`C07-05 ${variantId} complete`).catch(() => {});
      await sandbox.dispose();
    }
  }
});
