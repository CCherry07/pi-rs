import assert from "node:assert/strict";
import { createServer } from "node:http";
import { readFile } from "node:fs/promises";
import { join, resolve } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

import { LEGACY_ORACLE_COMMIT } from "../drivers/manifest.mjs";
import {
  NetworkSandboxError,
  assertFormalLabelAllowed,
  assertLoopbackUrl,
  createNetworkSandboxPolicy,
  scrubNetworkEnvironment,
} from "../drivers/network-sandbox.mjs";

const repositoryRoot = resolve(fileURLToPath(new URL("../../..", import.meta.url)));

test("scrubNetworkEnvironment strips proxy and credential variables while setting offline loopback controls", () => {
  const scrubbed = scrubNetworkEnvironment({
    PATH: "/usr/bin:/bin",
    HTTP_PROXY: "http://proxy.internal:8080",
    https_proxy: "http://proxy.internal:8080",
    ALL_PROXY: "socks5://proxy.internal:1080",
    OPENAI_API_KEY: "sk-live-secret",
    ANTHROPIC_API_KEY: "sk-ant-secret",
    GITHUB_TOKEN: "ghp_secret",
    NPM_TOKEN: "npm_secret",
    SAFE_VAR: "keep-me",
  });
  assert.equal(scrubbed.SAFE_VAR, "keep-me");
  assert.equal(scrubbed.PI_OFFLINE, "1");
  assert.equal(scrubbed.PI_SKIP_VERSION_CHECK, "1");
  assert.equal(scrubbed.NO_PROXY, "127.0.0.1,localhost,::1");
  for (const key of [
    "HTTP_PROXY",
    "https_proxy",
    "ALL_PROXY",
    "OPENAI_API_KEY",
    "ANTHROPIC_API_KEY",
    "GITHUB_TOKEN",
    "NPM_TOKEN",
  ]) {
    assert.equal(Object.hasOwn(scrubbed, key), false, `Expected ${key} to be scrubbed`);
  }
});

test("network sandbox allows loopback traffic and denies external destinations", async () => {
  const server = createServer((_req, res) => {
    res.writeHead(200, { "content-type": "text/plain" });
    res.end("LOOPBACK_OK");
  });
  await new Promise((r) => server.listen(0, "127.0.0.1", r));
  try {
    const { port } = server.address();
    const loopbackUrl = `http://127.0.0.1:${port}/health`;
    assert.doesNotThrow(() => assertLoopbackUrl(loopbackUrl));
    const response = await fetch(loopbackUrl);
    assert.equal(response.status, 200);
    assert.equal(await response.text(), "LOOPBACK_OK");

    for (const external of [
      "https://api.openai.com/v1/chat/completions",
      "https://example.com/",
      "http://192.0.2.1:8080/test",
    ]) {
      assert.throws(
        () => assertLoopbackUrl(external),
        (err) => err instanceof NetworkSandboxError && err.code === "ERR_NETWORK_EXTERNAL_DENIED",
      );
    }
  } finally {
    await new Promise((r) => server.close(r));
  }
});

test("unavailable required isolation yields Blocked and routine mode cannot claim formal status", () => {
  const blockedPolicy = createNetworkSandboxPolicy({
    mode: "formal",
    platform: "linux",
    isolationAvailable: false,
  });
  assert.equal(blockedPolicy.state, "Blocked");
  assert.equal(blockedPolicy.formalEligible, false);
  assert.match(blockedPolicy.reason, /isolation/i);
  assert.throws(
    () => assertFormalLabelAllowed(blockedPolicy),
    (err) => err instanceof NetworkSandboxError && err.code === "ERR_NETWORK_BLOCKED",
  );

  const routinePolicy = createNetworkSandboxPolicy({
    mode: "routine",
    platform: "linux",
    isolationAvailable: false,
  });
  assert.equal(routinePolicy.state, "Routine");
  assert.equal(routinePolicy.formalEligible, false);
  assert.throws(
    () => assertFormalLabelAllowed(routinePolicy),
    (err) => err instanceof NetworkSandboxError && err.code === "ERR_NETWORK_NOT_FORMAL",
  );

  const formalReady = createNetworkSandboxPolicy({
    mode: "formal",
    platform: "linux",
    isolationAvailable: true,
  });
  assert.equal(formalReady.state, "Formal");
  assert.equal(formalReady.formalEligible, true);
  assert.doesNotThrow(() => assertFormalLabelAllowed(formalReady));
});

test("formal workflow pins exact Legacy oracle commit, separates offline build, and aggregates shards", async () => {
  const workflowPath = join(repositoryRoot, ".github", "workflows", "legacy-core-conformance.yml");
  const yaml = await readFile(workflowPath, "utf8");
  assert.match(yaml, /workflow_dispatch:/);
  assert.match(yaml, /earendil-works\/pi/);
  assert.ok(yaml.includes(LEGACY_ORACLE_COMMIT), "Workflow must pin exact legacy oracle SHA");
  assert.match(yaml, /build:offline/);
  assert.match(yaml, /finalize-shards/);
  assert.match(yaml, /ubuntu-24\.04/);
  assert.match(yaml, /macos-15/);
  assert.match(yaml, /windows-2025/);
});
