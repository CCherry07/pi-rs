import { writeFileSync } from "node:fs";
import { createInterface } from "node:readline";

const marker = process.env.PI_CONFORMANCE_MCP_MARKER;
if (marker) writeFileSync(marker, JSON.stringify({ pid: process.pid }));

const lines = createInterface({ input: process.stdin, crlfDelay: Infinity });
for await (const line of lines) {
  const message = JSON.parse(line);
  if (!("id" in message)) continue;
  let result;
  if (message.method === "initialize") {
    result = {
      protocolVersion: "2025-06-18",
      capabilities: { tools: {} },
      serverInfo: { name: "lifecycle-fixture", version: "1.0.0" },
    };
  } else if (message.method === "tools/list") {
    result = { tools: [{ name: "lifecycle_echo", inputSchema: { type: "object" } }] };
  } else if (message.method === "tools/call") {
    result = { content: [{ type: "text", text: String(message.params?.arguments?.text ?? "") }] };
  } else if (message.method === "ping") {
    result = {};
  } else {
    process.stdout.write(`${JSON.stringify({
      jsonrpc: "2.0",
      id: message.id,
      error: { code: -32601, message: "Method not found" },
    })}\n`);
    continue;
  }
  process.stdout.write(`${JSON.stringify({ jsonrpc: "2.0", id: message.id, result })}\n`);
}
