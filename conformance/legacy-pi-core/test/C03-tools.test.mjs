import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { createHash } from "node:crypto";
import { readFile, realpath, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { isAbsolute, join } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";

import { createScenarioSandbox } from "../drivers/sandbox.mjs";
import { ProcessRegistry } from "../drivers/process-registry.mjs";
import { runProductScenario } from "../drivers/product.mjs";
import { createRustStandaloneDriver } from "../drivers/rust-standalone.mjs";
import { sha256File } from "../drivers/artifacts.mjs";
import {
  C03_01,
  prepareFilesystemJourney,
  projectFilesystemJourney,
} from "../scenarios/C03-01.mjs";
import {
  C03_02,
  prepareSearchJourney,
  projectSearchJourney,
} from "../scenarios/C03-02.mjs";
import {
  C03_03,
  prepareShellJourney,
  projectShellJourney,
} from "../scenarios/C03-03.mjs";
import {
  C03_04,
  prepareImageJourney,
  projectImageJourney,
} from "../scenarios/C03-04.mjs";
import * as providerScript from "../fixtures/provider-script.mjs";

const declarations = [
  ["C03-01", [
    "filesystem-mutation",
    "relative-path",
    "parent-relative-path",
    "home-relative-path",
    "absolute-path",
  ]],
  ["C03-02", [
    "search-ordering",
    "search-context",
    "search-truncation",
  ]],
  ["C03-03", [
    "shell-stream",
    "shell-exit",
    "shell-timeout",
    "shell-cancel",
    "descendant-cleanup",
    "powershell",
  ]],
  ["C03-04", [
    "image-input",
    "tool-result-image-normalization",
  ]],
];
const execFileAsync = promisify(execFile);
const repositoryRoot = fileURLToPath(new URL("../../..", import.meta.url));
let rustDriverPromise;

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

test("C03 scenarios expose every current coding-tool variant", async () => {
  for (const [scenarioId, variants] of declarations) {
    const module = await import(`../scenarios/${scenarioId}.mjs`);
    const definition = module[scenarioId.replace("-", "_")];
    assert.ok(definition, `${scenarioId} definition`);
    for (const variantId of variants) {
      const scenario = definition.createScenario({
        cell: {
          scenarioId,
          variantId,
          endpoint: "rust-standalone",
          platform: process.platform === "darwin" ? "macos" : "linux",
          acceptanceKind: "dual",
        },
      });
      assert.equal(
        scenario.mode,
        scenarioId === "C03-04" && variantId === "image-input" ? "print" : "rpc",
        `${scenarioId}/${variantId}`,
      );
      assert.match(scenario.prepareExport, /^prepare/u, `${scenarioId}/${variantId}`);
      assert.match(scenario.projectorExport, /^project/u, `${scenarioId}/${variantId}`);
    }
  }
});

test("coding-tools fixture plans current filesystem path and mutation journeys", async () => {
  const fixture = await import("../fixtures/coding-tools.mjs");
  const sandbox = await createScenarioSandbox({
    root: tmpdir(),
    cellKey: "C03-01/filesystem-plans",
  });
  try {
    for (const variantId of declarations[0][1]) {
      const plan = fixture.filesystemPlan({ sandbox, variantId });
      assert.equal(plan.variant, variantId);
      assert.ok(isAbsolute(plan.actualPath), variantId);
      assert.ok(plan.turns.length >= 2, variantId);
      assert.equal(plan.turns.at(-1)[0].name, "read", variantId);
      assert.equal(plan.expectedContent, "alpha\ngamma\n", variantId);
    }
  } finally {
    await sandbox.dispose();
  }
});

test("C03-01 projects exact bytes and complete result-before-request ordering", async () => {
  const fixture = await import("../fixtures/coding-tools.mjs");
  const sandbox = await createScenarioSandbox({
    root: tmpdir(),
    cellKey: "C03-01/filesystem-projection",
  });
  try {
    const plan = fixture.filesystemPlan({ sandbox, variantId: "filesystem-mutation" });
    await writeFile(plan.actualPath, plan.expectedContent);
    const records = [
      { type: "response", id: "c03-01:filesystem-mutation:prompt", command: "prompt", success: true },
      ...plan.turns.flatMap((calls) => calls.flatMap((call) => [
        { type: "tool_execution_start", toolCallId: call.id, toolName: call.name },
        { type: "tool_execution_end", toolCallId: call.id, toolName: call.name, isError: false },
        { type: "message_end", message: { role: "toolResult", toolCallId: call.id, toolName: call.name } },
      ])),
      { type: "message_end", message: { role: "assistant", content: [], stopReason: "stop" } },
      { type: "agent_end", messages: [], willRetry: false },
      { type: "agent_settled", aborted: false },
    ];
    const providerHistory = plan.turns.map((calls, index) => ({
      index,
      body: {
        messages: index === 0
          ? [{ role: "user", content: "run filesystem journey" }]
          : [{ role: "tool", tool_call_id: plan.turns[index - 1][0].id, content: "ok" }],
      },
      rawBody: "{}",
      state: "released",
      clientAborted: false,
    }));
    providerHistory.push({
      index: plan.turns.length,
      body: {
        messages: [{
          role: "tool",
          tool_call_id: plan.turns.at(-1)[0].id,
          content: plan.expectedContent,
        }],
      },
      rawBody: "{}",
      state: "released",
      clientAborted: false,
    });

    const projected = await projectFilesystemJourney({
      endpoint: "rust-standalone",
      outcome: { status: "exited", exitCode: 0, signal: null },
      stdout: `${records.map(JSON.stringify).join("\n")}\n`,
      providerHistory,
      codingToolsEvidence: { plan },
    });
    assert.equal(projected.succeeded, true, JSON.stringify(projected));
    assert.equal(projected.sideEffect.sha256, createHash("sha256").update(plan.expectedContent).digest("hex"));
    assert.deepEqual(projected.tools.resultOrder, ["c03-write", "c03-edit", "c03-read"]);
    assert.equal(projected.continuation.complete, true);
  } finally {
    await sandbox.dispose();
  }
});

test("C03-01 preparation wires verified fixtures and one provider turn per mutation", async () => {
  const codingTools = await import("../fixtures/coding-tools.mjs");
  const manifest = JSON.parse(await readFile(new URL("../manifest.json", import.meta.url), "utf8"));
  const definition = manifest.scenarios.find(({ id }) => id === "C03-01");
  assert.deepEqual(definition.fixtures, ["coding-tools", "provider-script"]);

  const sandbox = await createScenarioSandbox({
    root: tmpdir(),
    cellKey: "C03-01/filesystem-preparation",
  });
  const registry = new ProcessRegistry();
  try {
    const prepared = await prepareFilesystemJourney({
      sandbox,
      registry,
      cell: {
        scenarioId: "C03-01",
        variantId: "filesystem-mutation",
        endpoint: "rust-standalone",
        platform: process.platform === "darwin" ? "macos" : "linux",
        acceptanceKind: "dual",
      },
      fixtures: {
        "coding-tools": codingTools,
        "provider-script": providerScript,
      },
    });
    assert.ok(prepared.arguments.includes("fixture"));
    assert.equal(prepared.rpcSteps.filter(({ control }) => typeof control === "function").length, 4);
    assert.deepEqual(
      prepared.rpcSteps.filter(({ waitFor }) => waitFor?.type === "agent_settled").at(-1)?.waitFor,
      { type: "agent_settled", aborted: false },
    );
  } finally {
    await registry.closeAll("C03-01 preparation test complete").catch(() => {});
    await sandbox.dispose();
  }
});

test("C03-01 runs every filesystem path form through the real Rust product", { timeout: 120_000 }, async () => {
  const codingTools = await import("../fixtures/coding-tools.mjs");
  for (const variantId of declarations[0][1]) {
    const cell = {
      scenarioId: "C03-01",
      variantId,
      endpoint: "rust-standalone",
      platform: process.platform === "darwin" ? "macos" : "linux",
      acceptanceKind: "dual",
    };
    const scenario = C03_01.createScenario({ cell });
    const sandbox = await createScenarioSandbox({
      root: join(tmpdir(), "pi-c03-product"),
      cellKey: `C03-01:${variantId}`,
    });
    const registry = new ProcessRegistry();
    try {
      const result = await runProductScenario(
        await rustDriver(),
        {
          ...scenario,
          prepare: (context) => prepareFilesystemJourney({
            ...context,
            fixtures: {
              "coding-tools": codingTools,
              "provider-script": providerScript,
            },
          }),
        },
        sandbox,
        registry,
      );
      const projected = await projectFilesystemJourney(result);
      assert.equal(projected.succeeded, true, `${variantId}: ${JSON.stringify(projected)}`);
    } finally {
      await registry.closeAll("C03-01 product test complete").catch(() => {});
      await sandbox.dispose();
    }
  }
});

test("coding-tools fixture creates deterministic search ordering context and truncation inputs", async () => {
  const fixture = await import("../fixtures/coding-tools.mjs");
  const sandbox = await createScenarioSandbox({
    root: tmpdir(),
    cellKey: "C03-02/search-plans",
  });
  try {
    for (const variantId of declarations[1][1]) {
      const plan = await fixture.searchPlan({ sandbox, variantId });
      assert.equal(plan.variant, variantId);
      assert.equal(plan.turns.length, 1);
      if (variantId === "search-ordering") {
        assert.deepEqual(plan.expectedOrder, ["alpha.txt", "Beta.txt", "nested/"]);
      } else if (variantId === "search-context") {
        assert.deepEqual(plan.expectedLines, ["before", "needle", "after"]);
      } else {
        assert.equal(plan.expectedMarker, "... [truncated]");
      }
    }
  } finally {
    await sandbox.dispose();
  }
});

test("C03-02 projects search ordering context and truncation evidence", async () => {
  const cases = [
    {
      variant: "search-ordering",
      outputs: [
        ["c03-ls", "ls", "alpha.txt\nBeta.txt\nnested/"],
        ["c03-find", "find", "alpha.txt\nBeta.txt\nnested/gamma.txt"],
      ],
    },
    {
      variant: "search-context",
      outputs: [[
        "c03-grep",
        "grep",
        "context.txt-1- before\ncontext.txt:2: needle\ncontext.txt-3- after",
      ]],
    },
    {
      variant: "search-truncation",
      outputs: [["c03-grep", "grep", `${"x".repeat(500)}... [truncated]`]],
    },
  ];
  for (const definition of cases) {
    const records = [
      {
        type: "response",
        id: `c03-02:${definition.variant}:prompt`,
        command: "prompt",
        success: true,
      },
      ...definition.outputs.flatMap(([toolCallId, toolName, text]) => [
        { type: "tool_execution_start", toolCallId, toolName },
        { type: "tool_execution_end", toolCallId, toolName, isError: false },
        {
          type: "message_end",
          message: {
            role: "toolResult",
            toolCallId,
            toolName,
            content: [{ type: "text", text }],
          },
        },
      ]),
      { type: "message_end", message: { role: "assistant", content: [], stopReason: "stop" } },
      { type: "agent_end", messages: [], willRetry: false },
      { type: "agent_settled", aborted: false },
    ];
    const projected = await projectSearchJourney({
      endpoint: "rust-standalone",
      outcome: { status: "exited", exitCode: 0, signal: null },
      stdout: `${records.map(JSON.stringify).join("\n")}\n`,
      providerHistory: [{ rawBody: "{}", body: {} }, { rawBody: "{}", body: {} }],
    });
    assert.equal(projected.variant, definition.variant);
    assert.equal(projected.succeeded, true, JSON.stringify(projected));
  }
});

test("C03-02 preparation drives one registered search-tool batch", async () => {
  const codingTools = await import("../fixtures/coding-tools.mjs");
  const sandbox = await createScenarioSandbox({
    root: tmpdir(),
    cellKey: "C03-02/search-preparation",
  });
  const registry = new ProcessRegistry();
  try {
    const prepared = await prepareSearchJourney({
      sandbox,
      registry,
      cell: {
        scenarioId: "C03-02",
        variantId: "search-ordering",
        endpoint: "rust-standalone",
        platform: process.platform === "darwin" ? "macos" : "linux",
        acceptanceKind: "dual",
      },
      fixtures: {
        "coding-tools": codingTools,
        "provider-script": providerScript,
      },
    });
    assert.equal(prepared.rpcSteps.filter(({ control }) => typeof control === "function").length, 2);
    assert.ok(prepared.arguments.includes("fixture"));
  } finally {
    await registry.closeAll("C03-02 preparation test complete").catch(() => {});
    await sandbox.dispose();
  }
});

test("C03-02 runs current search tools through the real Rust product", { timeout: 90_000 }, async () => {
  const codingTools = await import("../fixtures/coding-tools.mjs");
  for (const variantId of declarations[1][1]) {
    const cell = {
      scenarioId: "C03-02",
      variantId,
      endpoint: "rust-standalone",
      platform: process.platform === "darwin" ? "macos" : "linux",
      acceptanceKind: "dual",
    };
    const scenario = C03_02.createScenario({ cell });
    const sandbox = await createScenarioSandbox({
      root: join(tmpdir(), "pi-c03-product"),
      cellKey: `C03-02:${variantId}`,
    });
    const registry = new ProcessRegistry();
    try {
      const result = await runProductScenario(
        await rustDriver(),
        {
          ...scenario,
          prepare: (context) => prepareSearchJourney({
            ...context,
            fixtures: {
              "coding-tools": codingTools,
              "provider-script": providerScript,
            },
          }),
        },
        sandbox,
        registry,
      );
      const projected = projectSearchJourney(result);
      assert.equal(projected.succeeded, true, `${variantId}: ${JSON.stringify(projected)}`);
    } finally {
      await registry.closeAll("C03-02 product test complete").catch(() => {});
      await sandbox.dispose();
    }
  }
});

test("shell-tree fixture uses observable barriers for shell lifecycle variants", async () => {
  const fixture = await import("../fixtures/shell-tree.mjs");
  const sandbox = await createScenarioSandbox({
    root: tmpdir(),
    cellKey: "C03-03/shell-plans",
  });
  try {
    const variants = process.platform === "win32"
      ? ["powershell"]
      : declarations[2][1].filter((variant) => variant !== "powershell");
    for (const variantId of variants) {
      const plan = await fixture.shellPlan({ sandbox, variantId });
      assert.equal(plan.variant, variantId);
      assert.equal(plan.calls.length, 1);
      assert.ok(["bash", "powershell"].includes(plan.calls[0].name));
      if (["shell-stream", "shell-cancel", "descendant-cleanup"].includes(variantId)) {
        assert.ok(plan.barrier, variantId);
      }
      if (["shell-stream", "shell-cancel"].includes(variantId)) {
        assert.ok(plan.readyFile, variantId);
      }
    }
  } finally {
    await sandbox.dispose();
  }
});

test("C03-03 projects stream exit timeout cancellation and cleanup outcomes", async () => {
  const cases = [
    ["shell-stream", "alpha\nbeta", false, false],
    ["shell-exit", "failure-output\n\nCommand exited with code 7", true, false],
    ["shell-timeout", "before-timeout\n\nCommand timed out after 0.05 seconds", true, false],
    ["shell-cancel", "before-cancel\n\nCommand aborted", true, true],
    ["descendant-cleanup", "descendant-started\n\nCommand aborted", true, true],
    ["powershell", "powershell-ok", false, false],
  ];
  for (const [variant, text, isError, aborted] of cases) {
    const records = [
      { type: "response", id: `c03-03:${variant}:prompt`, command: "prompt", success: true },
      { type: "tool_execution_start", toolCallId: "c03-shell", toolName: variant === "powershell" ? "powershell" : "bash" },
      {
        type: "tool_execution_update",
        toolCallId: "c03-shell",
        partialResult: { content: [{ type: "text", text: text.split("\n", 1)[0] }] },
      },
      { type: "tool_execution_end", toolCallId: "c03-shell", isError },
      ...(!aborted ? [{
        type: "message_end",
        message: {
          role: "toolResult",
          toolCallId: "c03-shell",
          toolName: variant === "powershell" ? "powershell" : "bash",
          content: [{ type: "text", text }],
          isError,
        },
      }] : []),
      {
        type: "message_end",
        message: {
          role: "assistant",
          content: [],
          stopReason: aborted ? "aborted" : "stop",
        },
      },
      { type: "agent_end", messages: [], willRetry: false },
      { type: "agent_settled", aborted },
    ];
    const projected = await projectShellJourney({
      endpoint: "rust-standalone",
      outcome: { status: "exited", exitCode: 0, signal: null },
      stdout: `${records.map(JSON.stringify).join("\n")}\n`,
      providerHistory: [{ rawBody: "{}", body: {} }, ...(aborted ? [] : [{ rawBody: "{}", body: {} }])],
      shellEvidence: variant === "descendant-cleanup"
        ? { descendantPid: 12345, descendantAlive: false }
        : undefined,
    });
    assert.equal(projected.variant, variant);
    assert.equal(projected.succeeded, true, JSON.stringify(projected));
    assert.match(projected.output.sha256, /^[0-9a-f]{64}$/u);
  }
});

test("C03-03 preparation releases or aborts only after observable shell barriers", async () => {
  const codingTools = await import("../fixtures/coding-tools.mjs");
  const shellTree = await import("../fixtures/shell-tree.mjs");
  const manifest = JSON.parse(await readFile(new URL("../manifest.json", import.meta.url), "utf8"));
  assert.deepEqual(
    manifest.scenarios.find(({ id }) => id === "C03-03").fixtures,
    ["coding-tools", "provider-script", "shell-tree"],
  );
  for (const variantId of ["shell-stream", "shell-cancel", "descendant-cleanup"]) {
    const sandbox = await createScenarioSandbox({
      root: tmpdir(),
      cellKey: `C03-03/${variantId}`,
    });
    const registry = new ProcessRegistry();
    try {
      const prepared = await prepareShellJourney({
        sandbox,
        registry,
        cell: {
          scenarioId: "C03-03",
          variantId,
          endpoint: "rust-standalone",
          platform: process.platform === "darwin" ? "macos" : "linux",
          acceptanceKind: "dual",
        },
        fixtures: {
          "coding-tools": codingTools,
          "provider-script": providerScript,
          "shell-tree": shellTree,
        },
      });
      assert.ok(prepared.rpcSteps.filter(({ control }) => typeof control === "function").length >= 2);
      assert.equal(
        prepared.rpcSteps.some(({ send }) => send?.type === "abort"),
        variantId !== "shell-stream",
      );
    } finally {
      await registry.closeAll("C03-03 preparation test complete").catch(() => {});
      await sandbox.dispose();
    }
  }
});

test("C03-03 runs Unix shell lifecycle variants through the real Rust product", {
  timeout: 120_000,
  skip: process.platform === "win32",
}, async () => {
  const codingTools = await import("../fixtures/coding-tools.mjs");
  const shellTree = await import("../fixtures/shell-tree.mjs");
  const variants = declarations[2][1].filter((variant) => variant !== "powershell");
  for (const variantId of variants) {
    const cell = {
      scenarioId: "C03-03",
      variantId,
      endpoint: "rust-standalone",
      platform: process.platform === "darwin" ? "macos" : "linux",
      acceptanceKind: "dual",
    };
    const scenario = C03_03.createScenario({ cell });
    const sandbox = await createScenarioSandbox({
      root: join(tmpdir(), "pi-c03-product"),
      cellKey: `C03-03:${variantId}`,
    });
    const registry = new ProcessRegistry();
    try {
      const result = await runProductScenario(
        await rustDriver(),
        {
          ...scenario,
          prepare: (context) => prepareShellJourney({
            ...context,
            fixtures: {
              "coding-tools": codingTools,
              "provider-script": providerScript,
              "shell-tree": shellTree,
            },
          }),
        },
        sandbox,
        registry,
      );
      const projected = projectShellJourney(result);
      assert.equal(projected.succeeded, true, `${variantId}: ${JSON.stringify(projected)}`);
    } finally {
      await registry.closeAll("C03-03 product test complete").catch(() => {});
      await sandbox.dispose();
    }
  }
});

test("coding-tools image fixture has stable source bytes and declared dimensions", async () => {
  const codingTools = await import("../fixtures/coding-tools.mjs");
  const plan = codingTools.imagePlan();
  const bytes = await readFile(plan.imagePath);
  assert.equal(bytes.subarray(0, 8).toString("hex"), "89504e470d0a1a0a");
  assert.deepEqual(plan.originalDimensions, { width: 2_400, height: 4_800 });
  assert.deepEqual(plan.normalizedDimensions, { width: 1_000, height: 2_000 });
  assert.equal(
    createHash("sha256").update(bytes).digest("hex"),
    plan.originalSha256,
  );
});

test("C03-04 selects the current product entry point for each image policy boundary", async () => {
  const manifest = JSON.parse(await readFile(new URL("../manifest.json", import.meta.url), "utf8"));
  assert.deepEqual(
    manifest.scenarios.find(({ id }) => id === "C03-04").fixtures,
    ["coding-tools", "provider-script"],
  );
  const base = {
    scenarioId: "C03-04",
    endpoint: "rust-standalone",
    platform: process.platform === "darwin" ? "macos" : "linux",
    acceptanceKind: "dual",
  };
  assert.equal(C03_04.createScenario({ cell: { ...base, variantId: "image-input" } }).mode, "print");
  assert.equal(
    C03_04.createScenario({ cell: { ...base, variantId: "tool-result-image-normalization" } }).mode,
    "rpc",
  );
});

test("C03-04 runs input and tool-result image normalization through the real Rust product", {
  timeout: 120_000,
}, async () => {
  const codingTools = await import("../fixtures/coding-tools.mjs");
  for (const variantId of declarations[3][1]) {
    const cell = {
      scenarioId: "C03-04",
      variantId,
      endpoint: "rust-standalone",
      platform: process.platform === "darwin" ? "macos" : "linux",
      acceptanceKind: "dual",
    };
    const scenario = C03_04.createScenario({ cell });
    const sandbox = await createScenarioSandbox({
      root: join(tmpdir(), "pi-c03-product"),
      cellKey: `C03-04:${variantId}`,
    });
    const registry = new ProcessRegistry();
    try {
      const result = await runProductScenario(
        await rustDriver(),
        {
          ...scenario,
          prepare: (context) => prepareImageJourney({
            ...context,
            fixtures: {
              "coding-tools": codingTools,
              "provider-script": providerScript,
            },
          }),
        },
        sandbox,
        registry,
      );
      const projected = await projectImageJourney(result);
      assert.equal(projected.succeeded, true, `${variantId}: ${JSON.stringify(projected)}`);
      assert.equal(projected.original.sha256, "fc743f6dadf483ff344e22daf8417674258cb1180d1381c820efe28ca1f6b3d2");
      assert.deepEqual(projected.normalized.dimensions, { width: 1_000, height: 2_000 });
    } finally {
      await registry.closeAll("C03-04 product test complete").catch(() => {});
      await sandbox.dispose();
    }
  }
});
