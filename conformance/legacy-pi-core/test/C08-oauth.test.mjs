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
import * as C0806Module from "../scenarios/C08-06.mjs";

const { C08_06, projectMcpOAuth } = C0806Module;
const execFileAsync = promisify(execFile);
const repositoryRoot = fileURLToPath(new URL("../../..", import.meta.url));
const platform = process.platform === "darwin"
  ? "macos"
  : process.platform === "win32"
    ? "windows"
    : "linux";
let rustDriverPromise;

const VARIANTS = [
  "oauth-storage",
  "oauth-login",
  "oauth-logout",
  "oauth-refresh",
  "oauth-crash-interoperability",
];

function cell(variantId, endpoint = "rust-standalone") {
  return {
    scenarioId: "C08-06",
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

test("C08-06 declares all five MCP OAuth storage, login, logout, refresh, and crash-interop variants", () => {
  for (const variantId of VARIANTS) {
    const scenario = C08_06.createScenario({ cell: cell(variantId) });
    assert.equal(scenario.mode, "rpc");
    assert.equal(scenario.prepareExport, "prepareMcpOAuth");
    assert.equal(scenario.projectorExport, "projectMcpOAuth");
  }
});

test("C08-06 verifies MCP OAuth login, storage, logout, refresh, and crash recovery without token leakage", async () => {
  for (const variantId of VARIANTS) {
    const sandbox = await createScenarioSandbox({
      root: join(tmpdir(), "pi-c08-06"),
      cellKey: `${variantId}-rust`,
    });
    const registry = new ProcessRegistry();
    try {
      const scenario = C08_06.createScenario({ cell: cell(variantId) });
      const result = await runProductScenario(
        await rustDriver(),
        { ...scenario, prepare: C0806Module[scenario.prepareExport] },
        sandbox,
        registry,
      );
      assert.deepEqual(
        result.outcome,
        { status: "exited", exitCode: 0, signal: null },
        `${variantId}: ${JSON.stringify({ stdout: result.stdout, stderr: result.stderr })}`,
      );
      const projected = await projectMcpOAuth(result);
      assert.equal(projected.succeeded, true, `${variantId}: ${JSON.stringify(projected, null, 2)}`);
      assert.equal(projected.tokenLeakedInOutput, false, `${variantId}: token leaked`);

      if (variantId === "oauth-login") {
        assert.equal(projected.tokenExchanged, true);
        assert.equal(projected.storeWritten, true);
      } else if (variantId === "oauth-storage") {
        assert.equal(projected.storeWritten, true);
        assert.equal(projected.authenticatedToolSucceeded, true);
      } else if (variantId === "oauth-logout") {
        assert.equal(projected.tokenExchanged, true);
        assert.equal(projected.credentialsClearedAfterLogout, true);
      } else if (variantId === "oauth-refresh") {
        assert.equal(projected.tokenRefreshed, true);
        assert.equal(projected.authenticatedToolSucceeded, true);
      } else if (variantId === "oauth-crash-interoperability") {
        assert.equal(projected.authenticatedToolSucceeded, true);
      }
    } finally {
      await registry.closeAll(`C08-06 ${variantId} complete`).catch(() => {});
      await sandbox.dispose();
    }
  }
});
