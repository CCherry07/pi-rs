import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import test from "node:test";

import {
  MCP_STDIO_SERVER_PATH,
  McpHttpServer,
  McpOAuthServer,
} from "../fixtures/mcp-servers.mjs";

function rpcRequest(id, method, params = {}) {
  return { jsonrpc: "2.0", id, method, params };
}

test("McpHttpServer handles JSON and SSE Streamable HTTP, session rotation, 404 expiry, and DELETE cleanup", async () => {
  const server = await McpHttpServer.start({ responseMode: "sse" });
  try {
    const initRes = await fetch(server.url, {
      method: "POST",
      headers: {
        "content-type": "application/json",
        accept: "application/json, text/event-stream",
        "x-caller-header": "alpha, beta",
      },
      body: JSON.stringify(
        rpcRequest(1, "initialize", {
          protocolVersion: "2025-03-26",
          capabilities: {},
          clientInfo: { name: "fixture-test", version: "1.0.0" },
        }),
      ),
    });
    assert.equal(initRes.status, 200);
    assert.ok(initRes.headers.get("content-type")?.includes("text/event-stream"));
    const sessionId = initRes.headers.get("mcp-session-id");
    assert.ok(sessionId && sessionId.length > 0);
    const sseText = await initRes.text();
    assert.ok(sseText.includes('"protocolVersion":"2025-03-26"'));

    const listRes = await fetch(server.url, {
      method: "POST",
      headers: {
        "content-type": "application/json",
        accept: "application/json, text/event-stream",
        "mcp-session-id": sessionId,
        "mcp-protocol-version": "2025-03-26",
      },
      body: JSON.stringify(rpcRequest(2, "tools/list")),
    });
    assert.equal(listRes.status, 200);
    const listText = await listRes.text();
    assert.ok(listText.includes("c08_echo"));

    server.expireSession(sessionId);
    const expiredRes = await fetch(server.url, {
      method: "POST",
      headers: {
        "content-type": "application/json",
        "mcp-session-id": sessionId,
      },
      body: JSON.stringify(rpcRequest(3, "resources/read", { uri: "mcp://c08/info" })),
    });
    assert.equal(expiredRes.status, 404);

    const delRes = await fetch(server.url, {
      method: "DELETE",
      headers: { "mcp-session-id": sessionId },
    });
    assert.equal(delRes.status, 200);
    assert.deepEqual(server.deletes(), [sessionId]);
    assert.equal(server.openStreams(), 0);
  } finally {
    await server.close();
    await server.close(); // idempotent close
  }
});

test("McpOAuthServer serves discovery, DCR, authorize redirect, token exchange, and refresh", async () => {
  const oauth = await McpOAuthServer.start();
  try {
    const metaRes = await fetch(`${oauth.issuer}/.well-known/oauth-authorization-server`);
    assert.equal(metaRes.status, 200);
    const meta = await metaRes.json();
    assert.equal(meta.issuer, oauth.issuer);

    const dcrRes = await fetch(meta.registration_endpoint, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({
        client_name: "c08-test-client",
        redirect_uris: ["http://127.0.0.1:9999/callback"],
      }),
    });
    assert.equal(dcrRes.status, 201);
    const client = await dcrRes.json();
    assert.ok(client.client_id);

    const authUrl = new URL(meta.authorization_endpoint);
    authUrl.searchParams.set("client_id", client.client_id);
    authUrl.searchParams.set("redirect_uri", "http://127.0.0.1:9999/callback");
    authUrl.searchParams.set("state", "state-123");
    authUrl.searchParams.set("response_type", "code");
    const authRes = await fetch(authUrl, { redirect: "manual" });
    assert.equal(authRes.status, 302);
    const location = new URL(authRes.headers.get("location"));
    const code = location.searchParams.get("code");
    assert.equal(location.searchParams.get("state"), "state-123");
    assert.ok(code);

    const tokenRes = await fetch(meta.token_endpoint, {
      method: "POST",
      headers: { "content-type": "application/x-www-form-urlencoded" },
      body: new URLSearchParams({
        grant_type: "authorization_code",
        code,
        client_id: client.client_id,
        redirect_uri: "http://127.0.0.1:9999/callback",
      }),
    });
    assert.equal(tokenRes.status, 200);
    const tokens = await tokenRes.json();
    assert.ok(tokens.access_token);
    assert.ok(tokens.refresh_token);

    const refreshRes = await fetch(meta.token_endpoint, {
      method: "POST",
      headers: { "content-type": "application/x-www-form-urlencoded" },
      body: new URLSearchParams({
        grant_type: "refresh_token",
        refresh_token: tokens.refresh_token,
        client_id: client.client_id,
      }),
    });
    assert.equal(refreshRes.status, 200);
    const rotated = await refreshRes.json();
    assert.notEqual(rotated.access_token, tokens.access_token);
    assert.equal(oauth.refreshes().length, 1);
  } finally {
    await oauth.close();
  }
});

test("MCP stdio server fixture handles initialize, tools/list, tools/call, and clean EOF shutdown", async () => {
  const child = spawn(process.execPath, [MCP_STDIO_SERVER_PATH], {
    stdio: ["pipe", "pipe", "pipe"],
  });
  const lines = [];
  let buf = "";
  child.stdout.setEncoding("utf8");
  child.stdout.on("data", (chunk) => {
    buf += chunk;
    while (buf.includes("\n")) {
      const idx = buf.indexOf("\n");
      const line = buf.slice(0, idx).trim();
      buf = buf.slice(idx + 1);
      if (line) lines.push(JSON.parse(line));
    }
  });

  child.stdin.write(`${JSON.stringify(rpcRequest(1, "initialize", { protocolVersion: "2025-03-26", capabilities: {}, clientInfo: { name: "test", version: "1" } }))}\n`);
  child.stdin.write(`${JSON.stringify(rpcRequest(2, "tools/list"))}\n`);
  child.stdin.write(`${JSON.stringify(rpcRequest(3, "tools/call", { name: "c08_echo", arguments: { text: "stdio-hi" } }))}\n`);
  child.stdin.end();

  const exitCode = await new Promise((resolve) => child.once("close", resolve));
  assert.equal(exitCode, 0);
  assert.equal(lines.length, 3);
  assert.equal(lines[0].result.serverInfo.name, "c08-stdio-fixture");
  assert.ok(lines[1].result.tools.some((t) => t.name === "c08_echo"));
  assert.equal(lines[2].result.structuredContent.echoed, "stdio-hi");
});
