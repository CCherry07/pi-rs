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
import * as C0903Module from "../scenarios/C09-03.mjs";

const { C09_03, projectRpcFrontend } = C0903Module;
const execFileAsync = promisify(execFile);
const repositoryRoot = fileURLToPath(new URL("../../..", import.meta.url));
const platform = process.platform === "darwin"
  ? "macos"
  : process.platform === "win32"
    ? "windows"
    : "linux";
let rustDriverPromise;
let rustNodeDriverPromise;

const RPC_VARIANTS = [
  "rpc-command",
  "rpc-correlation",
  "rpc-queue",
  "rpc-dialog",
  "rpc-cancel",
  "rpc-eof",
  "rpc-signal",
  "rpc-backpressure",
];

function cell(variantId, endpoint = "rust-standalone") {
  return {
    scenarioId: "C09-03",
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

test("C09-03 declares all eight RPC lifecycle variants", () => {
  for (const variantId of RPC_VARIANTS) {
    const endpoint = variantId === "rpc-dialog" ? "rust-node" : "rust-standalone";
    const scenario = C09_03.createScenario({ cell: cell(variantId, endpoint) });
    assert.equal(scenario.mode, "rpc");
    assert.equal(scenario.prepareExport, "prepareRpcFrontend");
    assert.equal(scenario.projectorExport, "projectRpcFrontend");
  }
});

test("C09-03 verifies RPC commands, correlation, queueing, dialogs, cancellation, EOF, signals, and backpressure", async () => {
  for (const variantId of RPC_VARIANTS) {
    const endpoint = variantId === "rpc-dialog" ? "rust-node" : "rust-standalone";
    const sandbox = await createScenarioSandbox({
      root: join(tmpdir(), "pi-c09-03"),
      cellKey: `${variantId}-${endpoint}`,
    });
    const registry = new ProcessRegistry();
    try {
      const scenario = C09_03.createScenario({ cell: cell(variantId, endpoint) });
      const driver = endpoint === "rust-node" ? await rustNodeDriver() : await rustDriver();
      const result = await runProductScenario(
        driver,
        { ...scenario, prepare: C0903Module[scenario.prepareExport] },
        sandbox,
        registry,
      );
      const projected = await projectRpcFrontend(result);
      assert.equal(projected.timedOut, false, `${variantId}: timed out`);

      if (variantId === "rpc-command") {
        assert.equal(projected.succeeded, true);
        assert.equal(projected.stateSucceeded, true);
        assert.equal(projected.unknownCommandRejected, true);
      } else if (variantId === "rpc-correlation") {
        assert.equal(projected.succeeded, true);
        assert.equal(projected.interleavedStateCorrelated, true);
      } else if (variantId === "rpc-queue") {
        assert.equal(projected.succeeded, true);
        assert.equal(projected.followUpDeliveredToProvider, true);
      } else if (variantId === "rpc-dialog") {
        assert.equal(projected.succeeded, true);
        assert.equal(projected.dialogRoundTripOk, true);
      } else if (variantId === "rpc-cancel") {
        assert.equal(projected.succeeded, true);
        assert.equal(projected.abortedSettled, true);
      } else if (variantId === "rpc-eof" || variantId === "rpc-signal") {
        assert.equal(projected.terminatedCleanly, true);
      } else if (variantId === "rpc-backpressure") {
        assert.equal(projected.succeeded, true);
        assert.equal(projected.allLinesValidJson, true);
        assert.equal(projected.backpressureStreamComplete, true);
      }
    } finally {
      await registry.closeAll(`C09-03 ${variantId} complete`).catch(() => {});
      await sandbox.dispose();
    }
  }
});
