import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { readFile, realpath } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";

import {
  ScriptedTurnServer,
  completionFrames,
} from "../fixtures/provider-script.mjs";
import { sha256File } from "../drivers/artifacts.mjs";
import { runProductScenario } from "../drivers/product.mjs";
import { ProcessRegistry } from "../drivers/process-registry.mjs";
import { createRustStandaloneDriver } from "../drivers/rust-standalone.mjs";
import { createScenarioSandbox } from "../drivers/sandbox.mjs";
import {
  C02_02,
  prepareToolContinuation,
  projectToolContinuation,
} from "../scenarios/C02-02.mjs";
import {
  C02_03,
  prepareProviderFailure,
  projectProviderFailure,
} from "../scenarios/C02-03.mjs";
import {
  C02_04,
  prepareCancellation,
  projectCancellation,
} from "../scenarios/C02-04.mjs";

const platform = process.platform === "darwin"
  ? "macos"
  : process.platform === "win32"
    ? "windows"
    : "linux";
const execFileAsync = promisify(execFile);
const repositoryRoot = fileURLToPath(new URL("../../..", import.meta.url));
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

function productResult(records, providerHistory) {
  return {
    endpoint: "rust-standalone",
    outcome: { status: "exited", exitCode: 0, signal: null },
    stdout: `${records.map(JSON.stringify).join("\n")}\n`,
    providerHistory,
  };
}

function providerRequest(index, messages, state = "released") {
  const body = { model: "fixture-model", messages };
  return {
    index,
    method: "POST",
    url: "/v1/chat/completions",
    headers: { "content-type": "application/json" },
    rawHeaders: ["content-type", "application/json"],
    rawBody: JSON.stringify(body),
    body,
    state,
    clientAborted: state === "client-aborted",
  };
}

function commandResponse(id, command, data = {}) {
  return { type: "response", id, command, success: true, data };
}

function assistant(text, stopReason = "stop", errorMessage) {
  return {
    role: "assistant",
    content: text.length === 0 ? [] : [{ type: "text", text }],
    stopReason,
    ...(errorMessage === undefined ? {} : { errorMessage }),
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

async function runRustScenario(module, definition, scenarioId, variantId) {
  const scenario = definition.createScenario({ cell: cell(scenarioId, variantId) });
  const sandbox = await createScenarioSandbox({
    root: join(tmpdir(), "pi-c02-product"),
    cellKey: `${scenarioId}:${variantId}`,
  });
  const registry = new ProcessRegistry();
  try {
    const result = await runProductScenario(
      await rustDriver(),
      { ...scenario, prepare: module[scenario.prepareExport] },
      sandbox,
      registry,
    );
    assert.deepEqual(
      result.outcome,
      { status: "exited", exitCode: 0, signal: null },
      JSON.stringify({ stdout: result.stdout, stderr: result.stderr }),
    );
    return module[scenario.projectorExport](result);
  } finally {
    await registry.closeAll("C02 product scenario complete").catch(() => {});
    await sandbox.dispose();
  }
}

test("C02 agent-turn scenarios declare every manifest variant", () => {
  const definitions = [
    [C02_02, "C02-02", ["serial-tool-continuation", "parallel-tool-continuation"]],
    [C02_03, "C02-03", ["transient-provider-failure", "permanent-provider-failure", "bounded-retry"]],
    [C02_04, "C02-04", ["pre-header-cancellation", "mid-stream-cancellation", "context-overflow"]],
  ];

  for (const [definition, scenarioId, variants] of definitions) {
    for (const variantId of variants) {
      const scenario = definition.createScenario({ cell: cell(scenarioId, variantId) });
      assert.equal(scenario.mode, "rpc");
      assert.match(scenario.prepareExport, /^prepare/u);
      assert.match(scenario.projectorExport, /^project/u);
      assert.deepEqual(scenario.normalizers, [
        "generated-uuids",
        "timestamps",
        "loopback-ports",
      ]);
    }
  }
});

test("C02 manifest cells load the provider-script fixture", async () => {
  const manifest = JSON.parse(await readFile(
    new URL("../manifest.json", import.meta.url),
    "utf8",
  ));
  const definitions = manifest.scenarios.filter(({ group }) => group === "C02");
  assert.equal(definitions.length, 4);
  for (const definition of definitions) {
    assert.deepEqual(definition.fixtures, ["provider-script"], definition.id);
  }
});

test("C02 preparations wire an isolated model and barrier-driven RPC steps", async () => {
  const definitions = [
    [prepareToolContinuation, cell("C02-02", "serial-tool-continuation")],
    [prepareProviderFailure, cell("C02-03", "transient-provider-failure")],
    [prepareCancellation, cell("C02-04", "pre-header-cancellation")],
  ];

  for (const [prepare, selectedCell] of definitions) {
    const sandbox = await createScenarioSandbox({
      root: join(tmpdir(), "pi-c02-agent-turn"),
      cellKey: `${selectedCell.scenarioId}:${selectedCell.variantId}`,
    });
    const registry = new ProcessRegistry();
    try {
      const prepared = await prepare({
        sandbox,
        registry,
        cell: selectedCell,
        fixtures: { "provider-script": { ScriptedTurnServer } },
      });
      assert.ok(prepared.arguments.includes("--provider"));
      assert.ok(prepared.arguments.includes("fixture"));
      assert.ok(prepared.arguments.includes("--model"));
      assert.ok(prepared.arguments.includes("fixture-model"));
      assert.ok(prepared.rpcSteps.some(({ control }) => typeof control === "function"));
      const models = JSON.parse(await readFile(join(sandbox.agentDir, "models.json"), "utf8"));
      assert.equal(models.providers.fixture.api, "openai-completions");
      assert.match(models.providers.fixture.baseUrl, /^http:\/\/127\.0\.0\.1:\d+\/v1$/u);
    } finally {
      await registry.closeAll("C02 preparation test complete").catch(() => {});
      await sandbox.dispose();
    }
  }
});

test("C02 verified-byte modules prepare through the supplied provider fixture", async () => {
  const fixtureSource = await readFile(new URL("../fixtures/provider-script.mjs", import.meta.url));
  const fixture = await import(`data:text/javascript;base64,${fixtureSource.toString("base64")}#provider-script`);
  const definitions = [
    ["C02-02", "serial-tool-continuation", "prepareToolContinuation"],
    ["C02-03", "permanent-provider-failure", "prepareProviderFailure"],
    ["C02-04", "context-overflow", "prepareCancellation"],
  ];

  for (const [scenarioId, variantId, prepareExport] of definitions) {
    const scenarioSource = await readFile(new URL(`../scenarios/${scenarioId}.mjs`, import.meta.url));
    const module = await import(
      `data:text/javascript;base64,${scenarioSource.toString("base64")}#${scenarioId}`
    );
    const sandbox = await createScenarioSandbox({
      root: join(tmpdir(), "pi-c02-verified-module"),
      cellKey: `${scenarioId}:${variantId}`,
    });
    const registry = new ProcessRegistry();
    try {
      const prepared = await module[prepareExport]({
        sandbox,
        registry,
        cell: cell(scenarioId, variantId),
        fixtures: { "provider-script": fixture },
      });
      assert.ok(prepared.rpcSteps.some(({ control }) => typeof control === "function"));
    } finally {
      await registry.closeAll("C02 verified module test complete").catch(() => {});
      await sandbox.dispose();
    }
  }
});

test("ScriptedTurnServer retains raw requests and releases a held completion", async (t) => {
  const server = await ScriptedTurnServer.start();
  t.after(() => server.close());

  const rawBody = '{"model":"fixture-model","messages":[{"role":"user","content":"hello"}]}';
  const responsePromise = fetch(`${server.baseUrl}/chat/completions`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: rawBody,
  });
  const request = await server.awaitRequest(0);

  assert.equal(request.rawBody, rawBody);
  assert.deepEqual(request.body, JSON.parse(rawBody));
  await server.release(0, { frames: completionFrames(["hel", "lo"]) });

  const response = await responsePromise;
  assert.equal(response.status, 200);
  assert.match(await response.text(), /data: \[DONE\]/u);
  assert.deepEqual(server.history().map(({ index, state }) => ({ index, state })), [
    { index: 0, state: "released" },
  ]);
});

test("ScriptedTurnServer exposes distinct pre-header and mid-stream failures", async (t) => {
  const server = await ScriptedTurnServer.start();
  t.after(() => server.close());

  const beforeHeaders = fetch(`${server.baseUrl}/chat/completions`, {
    method: "POST",
    body: "{}",
  });
  await server.awaitRequest(0);
  await server.failBeforeHeaders(0);
  await assert.rejects(beforeHeaders);

  const midStream = fetch(`${server.baseUrl}/chat/completions`, {
    method: "POST",
    body: "{}",
  });
  await server.awaitRequest(1);
  await server.failMidStream(1, { frames: completionFrames(["partial"], { terminal: false }) });
  const partialResponse = await midStream;
  await assert.rejects(partialResponse.text());

  assert.deepEqual(server.history().map(({ state }) => state), [
    "failed-before-headers",
    "failed-mid-stream",
  ]);
});

test("C02-02 projects serial and parallel completion order while preserving result order", async () => {
  for (const [variant, endOrder] of [
    ["serial-tool-continuation", ["call-1", "call-2"]],
    ["parallel-tool-continuation", ["call-2", "call-1"]],
  ]) {
    const prefix = `c02-02:${variant}`;
    const records = [
      commandResponse(`${prefix}:prompt`, "prompt", { disposition: "started" }),
      { type: "tool_execution_start", toolCallId: "call-1", toolName: "bash", args: {} },
      { type: "tool_execution_start", toolCallId: "call-2", toolName: "bash", args: {} },
      ...endOrder.map((toolCallId) => ({
        type: "tool_execution_end",
        toolCallId,
        toolName: "bash",
        result: { content: [{ type: "text", text: toolCallId }] },
        isError: false,
      })),
      { type: "message_end", message: { role: "toolResult", toolCallId: "call-1" } },
      { type: "message_end", message: { role: "toolResult", toolCallId: "call-2" } },
      { type: "message_end", message: assistant("done") },
      { type: "agent_end", messages: [], willRetry: false },
      { type: "agent_settled", aborted: false },
    ];
    const history = [
      providerRequest(0, [{ role: "user", content: "run tools" }]),
      providerRequest(1, [
        { role: "user", content: "run tools" },
        {
          role: "assistant",
          tool_calls: [
            { id: "call-1", type: "function", function: { name: "bash", arguments: "{}" } },
            { id: "call-2", type: "function", function: { name: "bash", arguments: "{}" } },
          ],
        },
        { role: "tool", tool_call_id: "call-1", content: "call-1" },
        { role: "tool", tool_call_id: "call-2", content: "call-2" },
      ]),
    ];

    const projected = await projectToolContinuation(productResult(records, history));
    assert.equal(projected.variant, variant);
    assert.equal(projected.succeeded, true, JSON.stringify(projected));
    assert.deepEqual(projected.tools.endOrder, endOrder);
    assert.deepEqual(projected.tools.resultOrder, ["call-1", "call-2"]);
    assert.equal(projected.continuation.resultsBeforeRequest, true);
    assert.equal(projected.provider.requestCount, 2);
    assert.equal(projected.terminal.agentEnds, 1);
    assert.equal(projected.terminal.settled, 1);
  }
});

test("C02-02 rejects a continuation request with a dangling tool call", async () => {
  const variant = "serial-tool-continuation";
  const prefix = `c02-02:${variant}`;
  const records = [
    commandResponse(`${prefix}:prompt`, "prompt", { disposition: "started" }),
    { type: "tool_execution_end", toolCallId: "call-1", isError: false },
    { type: "tool_execution_end", toolCallId: "call-2", isError: false },
    { type: "message_end", message: { role: "toolResult", toolCallId: "call-1" } },
    { type: "message_end", message: { role: "toolResult", toolCallId: "call-2" } },
    { type: "agent_end", messages: [], willRetry: false },
    { type: "agent_settled", aborted: false },
  ];
  const history = [
    providerRequest(0, [{ role: "user", content: "run tools" }]),
    providerRequest(1, [
      { role: "assistant", tool_calls: [{ id: "call-1" }, { id: "call-2" }] },
      { role: "tool", tool_call_id: "call-1", content: "call-1" },
    ]),
  ];

  const projected = await projectToolContinuation(productResult(records, history));
  assert.equal(projected.continuation.resultsBeforeRequest, false);
  assert.equal(projected.succeeded, false);
});

test("C02-03 distinguishes transient permanent and exhausted retry outcomes", async () => {
  const cases = [
    {
      variant: "transient-provider-failure",
      agentEnds: [true, false],
      retryStarts: [1],
      retryEnd: { success: true, attempt: 1 },
      requests: 2,
      final: assistant("recovered"),
      errorClass: "transient",
    },
    {
      variant: "permanent-provider-failure",
      agentEnds: [false],
      retryStarts: [],
      requests: 1,
      final: assistant("", "error", "400 invalid_request_error"),
      errorClass: "permanent",
    },
    {
      variant: "bounded-retry",
      agentEnds: [true, true, false],
      retryStarts: [1, 2],
      retryEnd: { success: false, attempt: 2, finalError: "Connection closed." },
      requests: 3,
      final: assistant("", "error", "Connection closed."),
      errorClass: "transient-exhausted",
    },
  ];

  for (const definition of cases) {
    const prefix = `c02-03:${definition.variant}`;
    const records = [
      commandResponse(`${prefix}:prompt`, "prompt", { disposition: "started" }),
      ...definition.retryStarts.map((attempt) => ({
        type: "auto_retry_start",
        attempt,
        maxAttempts: 2,
        delayMs: 0,
        errorMessage: "Connection closed.",
      })),
      ...(definition.retryEnd === undefined
        ? []
        : [{ type: "auto_retry_end", ...definition.retryEnd }]),
      ...definition.agentEnds.map((willRetry) => ({ type: "agent_end", messages: [], willRetry })),
      { type: "message_end", message: definition.final },
      { type: "agent_settled", aborted: false },
    ];
    const history = Array.from({ length: definition.requests }, (_, index) =>
      providerRequest(index, [{ role: "user", content: "classify failure" }]));

    const projected = await projectProviderFailure(productResult(records, history));
    assert.equal(projected.variant, definition.variant);
    assert.equal(projected.succeeded, true, JSON.stringify(projected));
    assert.equal(projected.error.class, definition.errorClass);
    assert.equal(projected.provider.requestCount, definition.requests);
    assert.equal(projected.retry.count, definition.retryStarts.length);
    assert.deepEqual(projected.terminal.willRetry, definition.agentEnds);
    assert.equal(projected.terminal.settled, 1);
  }
});

test("C02-04 cancellation and overflow settle once without an extra provider request", async () => {
  const cases = [
    {
      variant: "pre-header-cancellation",
      state: "client-aborted",
      updates: [],
      final: assistant("", "aborted", "Request was aborted"),
      aborted: true,
      terminalClass: "cancelled-before-headers",
    },
    {
      variant: "mid-stream-cancellation",
      state: "client-aborted",
      updates: [{
        type: "message_update",
        assistantMessageEvent: { type: "text_delta", delta: "partial" },
      }],
      final: assistant("partial", "aborted", "Request was aborted"),
      aborted: true,
      terminalClass: "cancelled-mid-stream",
    },
    {
      variant: "context-overflow",
      state: "released",
      updates: [],
      final: assistant("", "error", "context_length_exceeded: maximum context length"),
      aborted: false,
      terminalClass: "context-overflow",
    },
  ];

  for (const definition of cases) {
    const prefix = `c02-04:${definition.variant}`;
    const records = [
      commandResponse(`${prefix}:prompt`, "prompt", { disposition: "started" }),
      ...definition.updates,
      { type: "message_end", message: definition.final },
      { type: "agent_end", messages: [definition.final], willRetry: false },
      { type: "agent_settled", aborted: definition.aborted },
    ];
    const history = [providerRequest(
      0,
      [{ role: "user", content: "terminal state" }],
      definition.state,
    )];

    const projected = await projectCancellation(productResult(records, history));
    assert.equal(projected.variant, definition.variant);
    assert.equal(projected.succeeded, true, JSON.stringify(projected));
    assert.equal(projected.provider.requestCount, 1);
    assert.equal(projected.terminal.class, definition.terminalClass);
    assert.equal(projected.terminal.agentEnds, 1);
    assert.equal(projected.terminal.settled, 1);
    assert.equal(projected.terminal.aborted, definition.aborted);
  }
});

test("C02-02 through C02-04 run through the real Rust RPC product", { timeout: 120_000 }, async () => {
  const definitions = [
    [
      { prepareToolContinuation, projectToolContinuation },
      C02_02,
      "C02-02",
      ["serial-tool-continuation", "parallel-tool-continuation"],
    ],
    [
      { prepareProviderFailure, projectProviderFailure },
      C02_03,
      "C02-03",
      ["transient-provider-failure", "permanent-provider-failure", "bounded-retry"],
    ],
    [
      { prepareCancellation, projectCancellation },
      C02_04,
      "C02-04",
      ["pre-header-cancellation", "mid-stream-cancellation", "context-overflow"],
    ],
  ];

  for (const [module, definition, scenarioId, variants] of definitions) {
    for (const variantId of variants) {
      const projected = await runRustScenario(module, definition, scenarioId, variantId);
      assert.equal(projected.succeeded, true, `${scenarioId}/${variantId}: ${JSON.stringify(projected)}`);
    }
  }
});
