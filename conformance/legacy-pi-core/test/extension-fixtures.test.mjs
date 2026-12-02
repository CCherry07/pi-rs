import assert from "node:assert/strict";
import { access } from "node:fs/promises";
import test from "node:test";

import {
  EXTENSION_FIXTURES,
  ExtensionControlServer,
  hashPayload,
} from "../fixtures/javascript-extensions.mjs";

test("extension fixture pack exposes all five extension modules on disk", async () => {
  for (const key of ["basic", "patches", "ui", "lifecycle", "provider"]) {
    const filePath = EXTENSION_FIXTURES[key];
    assert.equal(typeof filePath, "string");
    assert.ok(filePath.endsWith(`${key}.ts`), `expected ${key}.ts, got ${filePath}`);
    await access(filePath);
  }
});

test("ExtensionControlServer records deterministic events and coordinates callback barriers", async () => {
  const server = await ExtensionControlServer.start();
  try {
    const postRes = await fetch(`${server.baseUrl}/event`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({
        generation: "gen-1",
        callback: "tool_call",
        phase: "enter",
        payloadHash: hashPayload({ ok: true }),
      }),
    });
    assert.equal(postRes.status, 200);
    assert.equal(server.events.length, 1);
    assert.equal(server.events[0].callback, "tool_call");
    assert.equal(server.events[0].phase, "enter");

    let gateResolved = false;
    const gatePromise = fetch(`${server.baseUrl}/gate/hold-1`).then(async (res) => {
      gateResolved = true;
      return res.json();
    });

    await server.awaitGateWaiter("hold-1");
    assert.equal(gateResolved, false);

    server.releaseGate("hold-1", { action: "proceed" });
    const body = await gatePromise;
    assert.equal(gateResolved, true);
    assert.deepEqual(body, { action: "proceed" });
  } finally {
    await server.close();
  }
});

test("extension fixture modules load cleanly and register expected contracts against a mock Pi API", async () => {
  for (const [name, filePath] of Object.entries(EXTENSION_FIXTURES)) {
    const mod = await import(filePath);
    assert.equal(typeof mod.default, "function", `${name} must export default function`);

    const tools = [];
    const commands = [];
    const hooks = [];
    const providers = [];
    const mockPi = {
      registerTool(def) {
        tools.push(def.name);
      },
      registerCommand(cmdName) {
        commands.push(cmdName);
      },
      on(event) {
        hooks.push(event);
      },
      registerProvider(providerName) {
        providers.push(providerName);
      },
      appendEntry() {},
      sendMessage() {},
    };

    mod.default(mockPi);

    if (name === "basic") {
      assert.deepEqual(tools, ["c07_echo_tool"]);
      assert.deepEqual(commands, ["c07_cmd"]);
      assert.ok(hooks.includes("before_agent_start"));
      assert.ok(hooks.includes("agent_start"));
      assert.ok(hooks.includes("agent_end"));
      assert.ok(hooks.includes("session_start"));
      assert.ok(hooks.includes("session_shutdown"));
    } else if (name === "patches") {
      assert.ok(hooks.includes("input"));
      assert.ok(hooks.includes("tool_result"));
      assert.ok(hooks.includes("before_provider_request"));
      assert.ok(commands.includes("c07_record_custom"));
    } else if (name === "ui") {
      assert.ok(commands.includes("c07_dialog"));
      assert.ok(commands.includes("c07_widget"));
    } else if (name === "lifecycle") {
      assert.deepEqual(tools, ["c07_lifecycle_tool"]);
      assert.ok(commands.includes("c07_lifecycle_cmd"));
      assert.ok(hooks.includes("session_start"));
      assert.ok(hooks.includes("session_shutdown"));
    } else if (name === "provider") {
      assert.deepEqual(providers, ["c07-ext-provider"]);
    }
  }
});
