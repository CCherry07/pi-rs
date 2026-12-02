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
import * as C0801Module from "../scenarios/C08-01.mjs";
import * as C0802Module from "../scenarios/C08-02.mjs";

const { C08_01, projectConfiguredMcp } = C0801Module;
const { C08_02, projectConfiguredMcpPolicy } = C0802Module;
const execFileAsync = promisify(execFile);
const repositoryRoot = fileURLToPath(new URL("../../..", import.meta.url));
const platform = process.platform === "darwin"
  ? "macos"
  : process.platform === "win32"
    ? "windows"
    : "linux";
let rustDriverPromise;

const C08_01_VARIANTS = [
  "configured-stdio",
  "configured-http-json",
  "configured-http-sse",
  "path-semantics",
  "caller-headers",
];

const C08_02_VARIANTS = [
  "partial-startup",
  "exposure-policy",
  "schema-projection",
];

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

test("C08-01 and C08-02 declare all configured transport, path, header, partial-startup, exposure, and schema variants", () => {
  for (const variantId of C08_01_VARIANTS) {
    const scenario = C08_01.createScenario({ cell: cell("C08-01", variantId) });
    assert.equal(scenario.mode, "rpc");
    assert.equal(scenario.prepareExport, "prepareConfiguredMcp");
    assert.equal(scenario.projectorExport, "projectConfiguredMcp");
  }
  for (const variantId of C08_02_VARIANTS) {
    const scenario = C08_02.createScenario({ cell: cell("C08-02", variantId) });
    assert.equal(scenario.mode, "rpc");
    assert.equal(scenario.prepareExport, "prepareConfiguredMcpPolicy");
    assert.equal(scenario.projectorExport, "projectConfiguredMcpPolicy");
  }
});

test("C08-01 connects configured stdio, HTTP JSON, HTTP SSE servers with path and caller-header semantics", async () => {
  for (const variantId of C08_01_VARIANTS) {
    const sandbox = await createScenarioSandbox({
      root: join(tmpdir(), "pi-c08-01"),
      cellKey: `${variantId}-rust`,
    });
    const registry = new ProcessRegistry();
    try {
      const scenario = C08_01.createScenario({ cell: cell("C08-01", variantId) });
      const result = await runProductScenario(
        await rustDriver(),
        { ...scenario, prepare: C0801Module[scenario.prepareExport] },
        sandbox,
        registry,
      );
      assert.deepEqual(
        result.outcome,
        { status: "exited", exitCode: 0, signal: null },
        `${variantId}: ${JSON.stringify({ stdout: result.stdout, stderr: result.stderr })}`,
      );
      const projected = await projectConfiguredMcp(result);
      assert.equal(projected.succeeded, true, `${variantId}: ${JSON.stringify(projected, null, 2)}`);
      assert.equal(projected.toolDeclared, true, `${variantId}: tool not declared`);
      assert.equal(projected.toolInvokedOk, true, `${variantId}: tool result not observed`);
      if (variantId === "path-semantics") {
        assert.equal(projected.relativeCwdMatched, true);
      }
      if (variantId === "caller-headers") {
        assert.equal(projected.callerHeaderReceived, true);
      }
    } finally {
      await registry.closeAll(`C08-01 ${variantId} complete`).catch(() => {});
      await sandbox.dispose();
    }
  }
});

test("C08-02 handles partial startup, exposure policy filtering, and schema projection", async () => {
  for (const variantId of C08_02_VARIANTS) {
    const sandbox = await createScenarioSandbox({
      root: join(tmpdir(), "pi-c08-02"),
      cellKey: `${variantId}-rust`,
    });
    const registry = new ProcessRegistry();
    try {
      const scenario = C08_02.createScenario({ cell: cell("C08-02", variantId) });
      const result = await runProductScenario(
        await rustDriver(),
        { ...scenario, prepare: C0802Module[scenario.prepareExport] },
        sandbox,
        registry,
      );
      assert.deepEqual(
        result.outcome,
        { status: "exited", exitCode: 0, signal: null },
        `${variantId}: ${JSON.stringify({ stdout: result.stdout, stderr: result.stderr })}`,
      );
      const projected = await projectConfiguredMcpPolicy(result);
      assert.equal(projected.succeeded, true, `${variantId}: ${JSON.stringify(projected, null, 2)}`);
      if (variantId === "partial-startup") {
        assert.equal(projected.healthyToolDeclared, true);
        assert.equal(projected.healthyToolInvokedOk, true);
      } else if (variantId === "exposure-policy") {
        assert.equal(projected.directToolDeclared, true);
        assert.equal(projected.hiddenToolDeclared, false);
      } else if (variantId === "schema-projection") {
        assert.equal(projected.inputSchemaHasTextRequired, true);
        assert.equal(projected.structuredResultObserved, true);
      }
    } finally {
      await registry.closeAll(`C08-02 ${variantId} complete`).catch(() => {});
      await sandbox.dispose();
    }
  }
});
