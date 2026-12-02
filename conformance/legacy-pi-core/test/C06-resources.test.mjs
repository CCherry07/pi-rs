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
import * as C0602Module from "../scenarios/C06-02.mjs";
import * as C0603Module from "../scenarios/C06-03.mjs";

const { C06_02, projectContextResources } = C0602Module;
const { C06_03, projectSkillTemplateResources } = C0603Module;
const execFileAsync = promisify(execFile);
const repositoryRoot = fileURLToPath(new URL("../../..", import.meta.url));
const platform = process.platform === "darwin"
  ? "macos"
  : process.platform === "win32"
    ? "windows"
    : "linux";
let rustDriverPromise;

const C06_02_VARIANTS = [
  "context-precedence",
  "multi-directory-context",
  "project-trust-context",
];

const C06_03_VARIANTS = [
  "skill-discovery",
  "template-discovery",
  "collision-diagnostics",
  "invocation",
  "reload-rerendering",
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

test("C06-02 and C06-03 declare all context, skill, template, collision, invocation, and reload variants", () => {
  for (const variantId of C06_02_VARIANTS) {
    const scenario = C06_02.createScenario({ cell: cell("C06-02", variantId) });
    assert.equal(scenario.mode, "print");
    assert.equal(scenario.prepareExport, "prepareContextResources");
    assert.equal(scenario.projectorExport, "projectContextResources");
  }
  for (const variantId of C06_03_VARIANTS) {
    const scenario = C06_03.createScenario({ cell: cell("C06-03", variantId) });
    assert.equal(scenario.mode, "rpc");
    assert.equal(scenario.prepareExport, "prepareSkillTemplateResources");
    assert.equal(scenario.projectorExport, "projectSkillTemplateResources");
  }
});

test("C06-02 enforces context file precedence, ancestor discovery order, and trust independence", async () => {
  for (const variantId of C06_02_VARIANTS) {
    const sandbox = await createScenarioSandbox({
      root: join(tmpdir(), "pi-c06-02"),
      cellKey: `${variantId}-rust`,
    });
    const registry = new ProcessRegistry();
    try {
      const scenario = C06_02.createScenario({ cell: cell("C06-02", variantId) });
      const result = await runProductScenario(
        await rustDriver(),
        { ...scenario, prepare: C0602Module[scenario.prepareExport] },
        sandbox,
        registry,
      );
      assert.deepEqual(
        result.outcome,
        { status: "exited", exitCode: 0, signal: null },
        `${variantId}: ${JSON.stringify({ stdout: result.stdout, stderr: result.stderr })}`,
      );
      const projected = await projectContextResources(result);
      assert.equal(projected.succeeded, true, `${variantId}: ${JSON.stringify(projected, null, 2)}`);
      assert.equal(projected.requestCount, 1);

      if (variantId === "context-precedence") {
        assert.equal(projected.hasCwdOverrideMarker, true);
        assert.equal(projected.hasCwdAgentsMarker, false);
        assert.equal(projected.hasCwdClaudeMarker, false);
        assert.equal(projected.hasParentAgentsMarker, true);
        assert.equal(projected.hasParentClaudeMarker, false);
      } else if (variantId === "multi-directory-context") {
        assert.deepEqual(projected.contextOrder, ["agent", "parent", "cwd"]);
      } else if (variantId === "project-trust-context") {
        assert.equal(projected.hasUntrustedContextMarker, true);
        assert.equal(projected.hasUntrustedSystemMarker, false);
        assert.equal(projected.hasUntrustedSkillMarker, false);
      }
    } finally {
      await registry.closeAll(`C06-02 ${variantId} complete`).catch(() => {});
      await sandbox.dispose();
    }
  }
});

test("C06-03 covers skill/template discovery, collisions, invocation, and generation reload isolation", async () => {
  for (const variantId of C06_03_VARIANTS) {
    const sandbox = await createScenarioSandbox({
      root: join(tmpdir(), "pi-c06-03"),
      cellKey: `${variantId}-rust`,
    });
    const registry = new ProcessRegistry();
    try {
      const scenario = C06_03.createScenario({ cell: cell("C06-03", variantId) });
      const result = await runProductScenario(
        await rustDriver(),
        { ...scenario, prepare: C0603Module[scenario.prepareExport] },
        sandbox,
        registry,
      );
      assert.deepEqual(
        result.outcome,
        { status: "exited", exitCode: 0, signal: null },
        `${variantId}: ${JSON.stringify({ stdout: result.stdout, stderr: result.stderr })}`,
      );
      const projected = await projectSkillTemplateResources(result);
      assert.equal(projected.succeeded, true, `${variantId}: ${JSON.stringify(projected, null, 2)}`);

      if (variantId === "skill-discovery") {
        assert.equal(projected.hasGlobalSkillInPrompt, true);
        assert.equal(projected.hasProjectSkillInPrompt, true);
        assert.equal(projected.hasGlobalSkillCommand, true);
        assert.equal(projected.hasProjectSkillCommand, true);
      } else if (variantId === "template-discovery") {
        assert.equal(projected.hasGlobalTemplateCommand, true);
        assert.equal(projected.hasProjectTemplateCommand, true);
      } else if (variantId === "collision-diagnostics") {
        assert.equal(projected.sharedSkillCommandCount, 1);
        assert.equal(projected.sharedTemplateCommandCount, 1);
        assert.equal(projected.winningSkillBodySent, true);
        assert.equal(projected.losingSkillBodySent, false);
      } else if (variantId === "invocation") {
        assert.equal(projected.skillExpandedInRequest, true);
        assert.equal(projected.templateExpandedInRequest, true);
      } else if (variantId === "reload-rerendering") {
        assert.equal(projected.inFlightKeptV1Skill, true);
        assert.equal(projected.inFlightSawV2Skill, false);
        assert.equal(projected.inFlightKeptV1Context, true);
        assert.equal(projected.inFlightSawV2Context, false);
        assert.equal(projected.reloadedSawV2Skill, true);
        assert.equal(projected.reloadedSawV1Skill, false);
        assert.equal(projected.reloadedSawV2Context, true);
        assert.equal(projected.reloadedSawV1Context, false);
      }
    } finally {
      await registry.closeAll(`C06-03 ${variantId} complete`).catch(() => {});
      await sandbox.dispose();
    }
  }
});
