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
import * as C0901Module from "../scenarios/C09-01.mjs";
import * as C0902Module from "../scenarios/C09-02.mjs";

const { C09_01, projectPrintFrontend } = C0901Module;
const { C09_02, projectNdjsonFrontend } = C0902Module;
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

test("C09-01 and C09-02 declare print and NDJSON frontend variants", () => {
  for (const variantId of ["print-final-output", "print-error-output"]) {
    const scenario = C09_01.createScenario({ cell: cell("C09-01", variantId) });
    assert.equal(scenario.mode, "print");
  }
  for (const variantId of ["ndjson-ordering", "ndjson-terminal-fields"]) {
    const scenario = C09_02.createScenario({ cell: cell("C09-02", variantId) });
    assert.equal(scenario.mode, "json");
  }
});

test("C09-01 verifies print final output and provider error exit/reporting", async () => {
  for (const variantId of ["print-final-output", "print-error-output"]) {
    const sandbox = await createScenarioSandbox({
      root: join(tmpdir(), "pi-c09-01"),
      cellKey: `${variantId}-rust`,
    });
    const registry = new ProcessRegistry();
    try {
      const scenario = C09_01.createScenario({ cell: cell("C09-01", variantId) });
      const result = await runProductScenario(
        await rustDriver(),
        { ...scenario, prepare: C0901Module[scenario.prepareExport] },
        sandbox,
        registry,
      );
      const projected = await projectPrintFrontend(result);
      if (variantId === "print-final-output") {
        assert.equal(projected.succeeded, true);
        assert.equal(projected.finalTextMatched, true);
        assert.equal(projected.protocolLeakedOnStdout, false);
      } else {
        assert.equal(projected.succeeded, false);
        assert.equal(projected.hasErrorOutput, true);
      }
    } finally {
      await registry.closeAll(`C09-01 ${variantId} complete`).catch(() => {});
      await sandbox.dispose();
    }
  }
});

test("C09-02 verifies NDJSON event ordering, UTF-8 framing, and terminal metadata", async () => {
  for (const variantId of ["ndjson-ordering", "ndjson-terminal-fields"]) {
    const sandbox = await createScenarioSandbox({
      root: join(tmpdir(), "pi-c09-02"),
      cellKey: `${variantId}-rust`,
    });
    const registry = new ProcessRegistry();
    try {
      const scenario = C09_02.createScenario({ cell: cell("C09-02", variantId) });
      const result = await runProductScenario(
        await rustDriver(),
        { ...scenario, prepare: C0902Module[scenario.prepareExport] },
        sandbox,
        registry,
      );
      assert.deepEqual(
        result.outcome,
        { status: "exited", exitCode: 0, signal: null },
        `${variantId}: ${JSON.stringify({ stdout: result.stdout, stderr: result.stderr })}`,
      );
      const projected = await projectNdjsonFrontend(result);
      assert.equal(projected.succeeded, true, `${variantId}: ${JSON.stringify(projected, null, 2)}`);
      assert.equal(projected.allLinesValidJson, true);
      assert.equal(projected.singleTerminalAgentEnd, true);
      if (variantId === "ndjson-ordering") {
        assert.equal(projected.lifecycleOrderValid, true);
        assert.equal(projected.utf8TextPreserved, true);
      } else {
        assert.equal(projected.hasTerminalStopReason, true);
        assert.equal(projected.hasTerminalUsage, true);
      }
    } finally {
      await registry.closeAll(`C09-02 ${variantId} complete`).catch(() => {});
      await sandbox.dispose();
    }
  }
});
