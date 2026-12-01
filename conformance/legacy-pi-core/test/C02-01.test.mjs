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
import * as C0201Module from "../scenarios/C02-01.mjs";

const { C02_01, projectTextStream } = C0201Module;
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
    scenarioId: "C02-01",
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

test("C02-01 declares both text-stream and terminal-metadata variants", () => {
  for (const variantId of ["text-stream", "terminal-metadata"]) {
    const scenario = C02_01.createScenario({ cell: cell(variantId) });
    assert.equal(scenario.mode, "rpc");
    assert.equal(scenario.prepareExport, "prepareTextStream");
    assert.equal(scenario.projectorExport, "projectTextStream");
    assert.deepEqual(scenario.normalizers, [
      "generated-uuids",
      "timestamps",
      "loopback-ports",
    ]);
  }
});

test("C02-01 runs text-stream and terminal-metadata through the real Rust RPC product", async () => {
  for (const variantId of ["text-stream", "terminal-metadata"]) {
    const sandbox = await createScenarioSandbox({
      root: join(tmpdir(), "pi-c02-01"),
      cellKey: `${variantId}-rust`,
    });
    const registry = new ProcessRegistry();
    try {
      const scenario = C02_01.createScenario({ cell: cell(variantId) });
      const result = await runProductScenario(
        await rustDriver(),
        { ...scenario, prepare: C0201Module[scenario.prepareExport] },
        sandbox,
        registry,
      );
      assert.deepEqual(
        result.outcome,
        { status: "exited", exitCode: 0, signal: null },
        `${variantId}: ${JSON.stringify({ stdout: result.stdout, stderr: result.stderr })}`,
      );
      const projected = await projectTextStream(result);
      assert.equal(projected.succeeded, true, `${variantId}: ${JSON.stringify(projected, null, 2)}`);
      assert.equal(projected.text, "Hello, streaming world!");
      assert.equal(projected.terminal.stopReason, "stop");
      assert.equal(projected.terminal.agentEnds, 1);
      assert.equal(projected.terminal.settled, 1);
      assert.equal(projected.terminal.aborted, false);
      assert.equal(projected.historyMatchesTerminal, true);
      if (variantId === "text-stream") {
        assert.ok(projected.stream.deltaCount >= 2);
      } else {
        assert.deepEqual(projected.usage, { input: 12, output: 5, totalTokens: 17 });
      }
    } finally {
      await registry.closeAll(`C02-01 ${variantId} complete`).catch(() => {});
      await sandbox.dispose();
    }
  }
});
