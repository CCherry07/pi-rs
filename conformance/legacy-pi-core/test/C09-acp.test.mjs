import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { realpath } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";

import { createScenarioSandbox } from "../drivers/sandbox.mjs";
import {
  ACP_VARIANTS,
  assertAcpEvidenceKind,
  runAcpScenarioVariant,
} from "../scenarios/C09-03-acp.mjs";

const execFileAsync = promisify(execFile);
const repositoryRoot = fileURLToPath(new URL("../../..", import.meta.url));
let rustCliPathPromise;

async function rustCliPath() {
  rustCliPathPromise ??= (async () => {
    await execFileAsync("cargo", ["build", "--locked", "-p", "pi-cli"], {
      cwd: repositoryRoot,
    });
    return realpath(join(repositoryRoot, "target", "debug", "pi"));
  })();
  return rustCliPathPromise;
}

test("C09-03-acp enforces Rust-only P evidence and rejects D for every ACP variant", () => {
  assert.deepEqual([...ACP_VARIANTS], [
    "acp-stable-v1-setup",
    "acp-transient-mcp",
    "acp-permission-prompt",
    "acp-cancellation",
    "acp-cleanup",
  ]);
  for (const variantId of ACP_VARIANTS) {
    assert.doesNotThrow(() =>
      assertAcpEvidenceKind({ endpoint: "rust-acp", variantId, evidenceState: "P" }),
    );
    assert.throws(
      () => assertAcpEvidenceKind({ endpoint: "rust-acp", variantId, evidenceState: "D" }),
      /ACP.*P/,
    );
  }
});

test("C09-03-acp verifies stable-v1 setup, transient MCP, permission prompts, cancellation, and EOF cleanup", async () => {
  const cliPath = await rustCliPath();
  for (const variantId of ACP_VARIANTS) {
    const sandbox = await createScenarioSandbox({
      root: join(tmpdir(), "pi-c09-acp"),
      cellKey: `${variantId}-rust-acp`,
    });
    try {
      const result = await runAcpScenarioVariant({ cliPath, sandbox, variantId });
      assert.equal(result.evidenceState, "P");
      assert.equal(result.exitCode, 0, `${variantId}: ${JSON.stringify(result, null, 2)}`);
      assert.equal(result.initialized, true);
      assert.ok(result.sessionId);

      if (variantId === "acp-stable-v1-setup") {
        assert.equal(result.promptCompleted, true);
      } else if (variantId === "acp-transient-mcp") {
        assert.equal(result.transientMcpConnected, true);
        assert.equal(result.diskMcpJsonCreated, false);
      } else if (variantId === "acp-permission-prompt") {
        assert.equal(result.permissionRequested, true);
        assert.equal(result.promptCompleted, true);
      } else if (variantId === "acp-cancellation") {
        assert.equal(result.cancelledStopReason, true);
      } else if (variantId === "acp-cleanup") {
        assert.equal(result.promptCompleted, true);
        assert.equal(result.openStreamsAtExit, 0);
      }
    } finally {
      await sandbox.dispose();
    }
  }
});
