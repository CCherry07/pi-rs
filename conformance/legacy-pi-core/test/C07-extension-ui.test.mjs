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
import * as C0703Module from "../scenarios/C07-03.mjs";

const { C07_03, projectExtensionUi } = C0703Module;
const repositoryRoot = fileURLToPath(new URL("../../..", import.meta.url));
const platform = process.platform === "darwin"
  ? "macos"
  : process.platform === "win32"
    ? "windows"
    : "linux";
let rustNodeDriverPromise;

const VARIANTS = [
  "node-hosted-ui-dialog",
  "node-hosted-ui-widget",
];

function cell(variantId, endpoint = "rust-node") {
  return {
    scenarioId: "C07-03",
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

test("C07-03 declares dialog and widget extension UI variants", () => {
  for (const variantId of VARIANTS) {
    const scenario = C07_03.createScenario({ cell: cell(variantId) });
    assert.equal(scenario.mode, "rpc");
    assert.equal(scenario.prepareExport, "prepareExtensionUi");
    assert.equal(scenario.projectorExport, "projectExtensionUi");
  }
});

test("C07-03 runs Node-hosted confirm/select/input dialogs and widget/notify requests on rust-node", async () => {
  for (const variantId of VARIANTS) {
    const sandbox = await createScenarioSandbox({
      root: join(tmpdir(), "pi-c07-03"),
      cellKey: `${variantId}-rust-node`,
    });
    const registry = new ProcessRegistry();
    try {
      const scenario = C07_03.createScenario({ cell: cell(variantId) });
      const result = await runProductScenario(
        await rustNodeDriver(),
        { ...scenario, prepare: C0703Module[scenario.prepareExport] },
        sandbox,
        registry,
      );
      assert.deepEqual(
        result.outcome,
        { status: "exited", exitCode: 0, signal: null },
        `${variantId}: ${JSON.stringify({ stdout: result.stdout, stderr: result.stderr })}`,
      );
      const projected = await projectExtensionUi(result);
      assert.equal(projected.succeeded, true, `${variantId}: ${JSON.stringify(projected, null, 2)}`);

      if (variantId === "node-hosted-ui-dialog") {
        assert.deepEqual(projected.dialogMethods, ["confirm", "select", "input"]);
        assert.deepEqual(projected.dialogResults, {
          confirmed: true,
          selected: "beta",
          entered: "typed-c07",
        });
      } else {
        assert.equal(projected.widgetSet, true);
        assert.deepEqual(projected.widgetLines, ["C07_WIDGET_LINE_1", "C07_WIDGET_LINE_2"]);
        assert.equal(projected.notifyEmitted, true);
      }
    } finally {
      await registry.closeAll(`C07-03 ${variantId} complete`).catch(() => {});
      await sandbox.dispose();
    }
  }
});
