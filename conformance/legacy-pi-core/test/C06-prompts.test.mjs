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
import * as C0601Module from "../scenarios/C06-01.mjs";

const { C06_01, projectPromptComposition } = C0601Module;
const execFileAsync = promisify(execFile);
const repositoryRoot = fileURLToPath(new URL("../../..", import.meta.url));
const platform = process.platform === "darwin"
  ? "macos"
  : process.platform === "win32"
    ? "windows"
    : "linux";
let rustDriverPromise;
let rustNodeDriverPromise;

const VARIANTS = [
  "default-prompt",
  "restricted-tool-prompt",
  "custom-prompt",
  "appended-prompt",
  "forced-prompt",
];

function cell(variantId, endpoint = "rust-standalone") {
  return {
    scenarioId: "C06-01",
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

test("C06-01 declares all five prompt composition variants", () => {
  for (const variantId of VARIANTS) {
    const scenario = C06_01.createScenario({ cell: cell(variantId) });
    assert.equal(scenario.mode, "print");
    assert.equal(scenario.prepareExport, "preparePromptComposition");
    assert.equal(scenario.projectorExport, "projectPromptComposition");
  }
});

test("C06-01 composes exact default, restricted-tool, custom, appended, and forced prompts through the product", async () => {
  for (const variantId of VARIANTS) {
    const endpoint = variantId === "forced-prompt" ? "rust-node" : "rust-standalone";
    const sandbox = await createScenarioSandbox({
      root: join(tmpdir(), "pi-c06-01"),
      cellKey: `${variantId}-${endpoint}`,
    });
    const registry = new ProcessRegistry();
    try {
      const scenario = C06_01.createScenario({ cell: cell(variantId, endpoint) });
      const driver = endpoint === "rust-node" ? await rustNodeDriver() : await rustDriver();
      const result = await runProductScenario(
        driver,
        { ...scenario, prepare: C0601Module[scenario.prepareExport] },
        sandbox,
        registry,
      );
      assert.deepEqual(
        result.outcome,
        { status: "exited", exitCode: 0, signal: null },
        `${variantId}: ${JSON.stringify({ stdout: result.stdout, stderr: result.stderr })}`,
      );
      const projected = await projectPromptComposition(result);
      assert.equal(projected.succeeded, true, `${variantId}: ${JSON.stringify(projected, null, 2)}`);
      assert.equal(typeof projected.historicalPromptFixtureRevision, "string");
      assert.ok(projected.historicalPromptFixtureRevision.length > 0);
      assert.equal(projected.requestCount, 1);

      if (variantId === "default-prompt") {
        assert.equal(projected.hasDefaultPreamble, true);
        assert.deepEqual(projected.sectionNames, ["tools", "rules", "docs", "cwd"]);
        assert.deepEqual(projected.declaredTools, ["bash", "edit", "read", "write"]);
        assert.equal(projected.mentionsBashFileRule, true);
        assert.equal(projected.includesNormalizedCwd, true);
      } else if (variantId === "restricted-tool-prompt") {
        assert.equal(projected.hasDefaultPreamble, true);
        assert.deepEqual(projected.sectionNames, ["tools", "rules", "docs", "cwd"]);
        assert.deepEqual(projected.declaredTools, ["grep", "read"]);
        assert.equal(projected.mentionsBashFileRule, false);
        assert.equal(projected.toolsSectionIncludesRead, true);
        assert.equal(projected.toolsSectionIncludesGrep, true);
        assert.equal(projected.toolsSectionIncludesBash, false);
      } else if (variantId === "custom-prompt") {
        assert.equal(projected.hasDefaultPreamble, false);
        assert.equal(projected.startsWithCustomPrompt, true);
        assert.deepEqual(projected.sectionNames, ["cwd"]);
        assert.equal(projected.includesNormalizedCwd, true);
      } else if (variantId === "appended-prompt") {
        assert.equal(projected.hasDefaultPreamble, true);
        assert.deepEqual(projected.sectionNames, ["tools", "rules", "docs", "addendum", "cwd"]);
        assert.equal(projected.includesAppendedText, true);
        assert.equal(projected.includesNormalizedCwd, true);
      } else if (variantId === "forced-prompt") {
        assert.equal(projected.exactForcedMatch, true);
        assert.deepEqual(projected.sectionNames, []);
        assert.equal(projected.includesAppendedText, false);
        assert.equal(projected.includesNormalizedCwd, false);
      }
    } finally {
      await registry.closeAll(`C06-01 ${variantId} complete`).catch(() => {});
      await sandbox.dispose();
    }
  }
});
