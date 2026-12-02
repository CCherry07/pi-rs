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
import * as C0702Module from "../scenarios/C07-02.mjs";

const { C07_02, projectExtensionPatchesProvider } = C0702Module;
const repositoryRoot = fileURLToPath(new URL("../../..", import.meta.url));
const platform = process.platform === "darwin"
  ? "macos"
  : process.platform === "win32"
    ? "windows"
    : "linux";
let rustNodeDriverPromise;

const VARIANTS = [
  "input-patch",
  "tool-result-patch",
  "custom-entry",
  "custom-message",
  "provider-registration",
];

function cell(variantId, endpoint = "rust-node") {
  return {
    scenarioId: "C07-02",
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

test("C07-02 declares all five patch, custom entry/message, and provider registration variants", () => {
  for (const variantId of VARIANTS) {
    const scenario = C07_02.createScenario({ cell: cell(variantId) });
    assert.equal(scenario.mode, "rpc");
    assert.equal(scenario.prepareExport, "prepareExtensionPatchesProvider");
    assert.equal(scenario.projectorExport, "projectExtensionPatchesProvider");
  }
});

test("C07-02 enforces input/tool-result patches, custom entries/messages, and extension provider routing on rust-node", async () => {
  for (const variantId of VARIANTS) {
    const sandbox = await createScenarioSandbox({
      root: join(tmpdir(), "pi-c07-02"),
      cellKey: `${variantId}-rust-node`,
    });
    const registry = new ProcessRegistry();
    try {
      const scenario = C07_02.createScenario({ cell: cell(variantId) });
      const result = await runProductScenario(
        await rustNodeDriver(),
        { ...scenario, prepare: C0702Module[scenario.prepareExport] },
        sandbox,
        registry,
      );
      assert.deepEqual(
        result.outcome,
        { status: "exited", exitCode: 0, signal: null },
        `${variantId}: ${JSON.stringify({ stdout: result.stdout, stderr: result.stderr })}`,
      );
      const projected = await projectExtensionPatchesProvider(result);
      assert.equal(projected.succeeded, true, `${variantId}: ${JSON.stringify(projected, null, 2)}`);

      if (variantId === "input-patch") {
        assert.equal(projected.inputPatchedInRequest, true);
        assert.equal(projected.rawInputAbsentFromRequest, true);
        assert.equal(projected.beforeProviderRequestObserved, true);
      } else if (variantId === "tool-result-patch") {
        assert.equal(projected.toolResultPatchedInRequest, true);
      } else if (variantId === "custom-entry") {
        assert.equal(projected.customEntryPersisted, true);
      } else if (variantId === "custom-message") {
        assert.equal(projected.customMessageDeliveredToProvider, true);
        assert.equal(projected.customMessagePersisted, true);
      } else if (variantId === "provider-registration") {
        assert.equal(projected.registeredProviderRouted, true);
        assert.equal(projected.registeredProviderModel, "c07-ext-model");
        assert.equal(projected.registeredProviderAuthMatched, true);
      }
    } finally {
      await registry.closeAll(`C07-02 ${variantId} complete`).catch(() => {});
      await sandbox.dispose();
    }
  }
});
