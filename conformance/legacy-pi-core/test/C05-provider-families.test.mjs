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
import * as C0504Module from "../scenarios/C05-04.mjs";

const { C05_04, projectProviderFamily } = C0504Module;
const execFileAsync = promisify(execFile);
const repositoryRoot = fileURLToPath(new URL("../../..", import.meta.url));
const platform = process.platform === "darwin"
  ? "macos"
  : process.platform === "win32"
    ? "windows"
    : "linux";
const allVariants = [
  "fake-oauth",
  "anthropic-messages",
  "openai-chat-completions",
  "openai-responses",
  "google-generate-content",
  "aws-bedrock-eventstream",
];
let rustDriverPromise;

function cell(variantId, endpoint = "rust-standalone") {
  return {
    scenarioId: "C05-04",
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

test("C05-04 declares fake-oauth and all five wire protocol families", () => {
  for (const variantId of allVariants) {
    const scenario = C05_04.createScenario({ cell: cell(variantId) });
    assert.equal(scenario.mode, "rpc");
    assert.equal(scenario.prepareExport, "prepareProviderFamily");
    assert.equal(scenario.projectorExport, "projectProviderFamily");
  }
});

test("C05-04 validates strict request/response projection for every protocol family and fake OAuth", async () => {
  for (const variantId of allVariants) {
    const sandbox = await createScenarioSandbox({
      root: join(tmpdir(), "pi-c05-04"),
      cellKey: `${variantId}-rust`,
    });
    const registry = new ProcessRegistry();
    try {
      const scenario = C05_04.createScenario({ cell: cell(variantId) });
      const result = await runProductScenario(
        await rustDriver(),
        { ...scenario, prepare: C0504Module[scenario.prepareExport] },
        sandbox,
        registry,
      );
      assert.deepEqual(
        result.outcome,
        { status: "exited", exitCode: 0, signal: null },
        `${variantId}: ${JSON.stringify({ stdout: result.stdout, stderr: result.stderr })}`,
      );
      const projected = await projectProviderFamily(result);
      assert.equal(projected.succeeded, true, `${variantId}: ${JSON.stringify(projected, null, 2)}`);
      assert.equal(projected.schemaValid, true);
      assert.equal(projected.authValid, true);
      assert.equal(projected.secretLeakedInOutput, false);
      assert.equal(projected.text, `family-${variantId}-ok`);
    } finally {
      await registry.closeAll(`C05-04 ${variantId} complete`).catch(() => {});
      await sandbox.dispose();
    }
  }
});
