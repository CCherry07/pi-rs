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
import * as C0803Module from "../scenarios/C08-03.mjs";
import * as C0804Module from "../scenarios/C08-04.mjs";
import * as C0805Module from "../scenarios/C08-05.mjs";

const { C08_03, projectMcpAuthority } = C0803Module;
const { C08_04, projectMcpRecoveryPolicy } = C0804Module;
const { C08_05, projectMcpLifecycleCleanup } = C0805Module;
const execFileAsync = promisify(execFile);
const repositoryRoot = fileURLToPath(new URL("../../..", import.meta.url));
const platform = process.platform === "darwin"
  ? "macos"
  : process.platform === "win32"
    ? "windows"
    : "linux";
let rustDriverPromise;

const C08_03_VARIANTS = [
  "protocol-authority",
  "session-authority",
  "resume-authority",
  "cancellation-authority",
];

const C08_04_VARIANTS = [
  "safe-resource-retry",
  "no-tool-replay",
];

const C08_05_VARIANTS = [
  "expired-session-replacement",
  "lazy-reconnect",
  "explicit-reconnect",
  "shutdown-cleanup",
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

test("C08-03, C08-04, and C08-05 declare all HTTP authority, recovery, and lifecycle variants", () => {
  for (const variantId of C08_03_VARIANTS) {
    const scenario = C08_03.createScenario({ cell: cell("C08-03", variantId) });
    assert.equal(scenario.mode, "rpc");
  }
  for (const variantId of C08_04_VARIANTS) {
    const scenario = C08_04.createScenario({ cell: cell("C08-04", variantId) });
    assert.equal(scenario.mode, "rpc");
  }
  for (const variantId of C08_05_VARIANTS) {
    const scenario = C08_05.createScenario({ cell: cell("C08-05", variantId) });
    assert.equal(scenario.mode, "rpc");
  }
});

test("C08-03 enforces protocol, session, resume, and cancellation authority on HTTP MCP", async () => {
  for (const variantId of C08_03_VARIANTS) {
    const sandbox = await createScenarioSandbox({
      root: join(tmpdir(), "pi-c08-03"),
      cellKey: `${variantId}-rust`,
    });
    const registry = new ProcessRegistry();
    try {
      const scenario = C08_03.createScenario({ cell: cell("C08-03", variantId) });
      const result = await runProductScenario(
        await rustDriver(),
        { ...scenario, prepare: C0803Module[scenario.prepareExport] },
        sandbox,
        registry,
      );
      assert.deepEqual(
        result.outcome,
        { status: "exited", exitCode: 0, signal: null },
        `${variantId}: ${JSON.stringify({ stdout: result.stdout, stderr: result.stderr })}`,
      );
      const projected = await projectMcpAuthority(result);
      assert.equal(projected.succeeded, true, `${variantId}: ${JSON.stringify(projected, null, 2)}`);
      assert.equal(projected.negotiatedProtocolUsed, true);
      assert.equal(projected.capturedSessionUsed, true);
      assert.equal(projected.openStreamsAtExit, 0);
    } finally {
      await registry.closeAll(`C08-03 ${variantId} complete`).catch(() => {});
      await sandbox.dispose();
    }
  }
});

test("C08-04 enforces safe recovery without replaying ambiguous tools/call side effects", async () => {
  for (const variantId of C08_04_VARIANTS) {
    const sandbox = await createScenarioSandbox({
      root: join(tmpdir(), "pi-c08-04"),
      cellKey: `${variantId}-rust`,
    });
    const registry = new ProcessRegistry();
    try {
      const scenario = C08_04.createScenario({ cell: cell("C08-04", variantId) });
      const result = await runProductScenario(
        await rustDriver(),
        { ...scenario, prepare: C0804Module[scenario.prepareExport] },
        sandbox,
        registry,
      );
      assert.deepEqual(
        result.outcome,
        { status: "exited", exitCode: 0, signal: null },
        `${variantId}: ${JSON.stringify({ stdout: result.stdout, stderr: result.stderr })}`,
      );
      const projected = await projectMcpRecoveryPolicy(result);
      assert.equal(projected.succeeded, true, `${variantId}: ${JSON.stringify(projected, null, 2)}`);
      if (variantId === "no-tool-replay") {
        assert.equal(projected.toolCallCount, 1);
      } else {
        assert.equal(projected.recoveredAfterDrop, true);
      }
    } finally {
      await registry.closeAll(`C08-04 ${variantId} complete`).catch(() => {});
      await sandbox.dispose();
    }
  }
});

test("C08-05 enforces expired-session replacement, lazy/explicit reconnect, and shutdown cleanup", async () => {
  for (const variantId of C08_05_VARIANTS) {
    const sandbox = await createScenarioSandbox({
      root: join(tmpdir(), "pi-c08-05"),
      cellKey: `${variantId}-rust`,
    });
    const registry = new ProcessRegistry();
    try {
      const scenario = C08_05.createScenario({ cell: cell("C08-05", variantId) });
      const result = await runProductScenario(
        await rustDriver(),
        { ...scenario, prepare: C0805Module[scenario.prepareExport] },
        sandbox,
        registry,
      );
      assert.deepEqual(
        result.outcome,
        { status: "exited", exitCode: 0, signal: null },
        `${variantId}: ${JSON.stringify({ stdout: result.stdout, stderr: result.stderr })}`,
      );
      const projected = await projectMcpLifecycleCleanup(result);
      assert.equal(projected.succeeded, true, `${variantId}: ${JSON.stringify(projected, null, 2)}`);
      assert.equal(projected.openStreamsAtExit, 0);
      if (variantId === "expired-session-replacement") {
        assert.equal(projected.sessionReplaced, true);
      } else if (variantId === "lazy-reconnect") {
        assert.equal(projected.idleDidNotReconnectEagerly, true);
      } else if (variantId === "explicit-reconnect") {
        assert.equal(projected.postExpiryToolSucceeded, true);
      } else if (variantId === "shutdown-cleanup") {
        assert.equal(projected.toolSucceeded, true);
        assert.equal(projected.openStreamsAtExit, 0);
      }
    } finally {
      await registry.closeAll(`C08-05 ${variantId} complete`).catch(() => {});
      await sandbox.dispose();
    }
  }
});
