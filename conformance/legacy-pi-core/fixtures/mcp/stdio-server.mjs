#!/usr/bin/env node
import { createInterface } from "node:readline";

const serverName = process.env.PI_C08_SERVER_NAME ?? "c08-stdio-fixture";
const cwdMarker = process.cwd();

const TOOLS = [
  {
    name: "c08_echo",
    description: "Deterministic MCP echo tool with outputSchema.",
    inputSchema: {
      type: "object",
      properties: {
        text: { type: "string", description: "Text to echo" },
      },
      required: ["text"],
    },
    outputSchema: {
      type: "object",
      properties: {
        echoed: { type: "string" },
        server: { type: "string" },
        cwd: { type: "string" },
      },
      required: ["echoed", "server", "cwd"],
    },
  },
  {
    name: "c08_secret_hidden",
    description: "Hidden-candidate MCP tool for exposure policy tests.",
    inputSchema: {
      type: "object",
      properties: {},
    },
  },
];

function respond(id, result) {
  process.stdout.write(`${JSON.stringify({ jsonrpc: "2.0", id, result })}\n`);
}

function respondError(id, code, message) {
  process.stdout.write(`${JSON.stringify({ jsonrpc: "2.0", id, error: { code, message } })}\n`);
}

const rl = createInterface({ input: process.stdin, crlfDelay: Infinity });
rl.on("line", (line) => {
  const trimmed = line.trim();
  if (!trimmed) return;
  let message;
  try {
    message = JSON.parse(trimmed);
  } catch {
    return;
  }
  const { id, method, params } = message;
  if (id === undefined || id === null) {
    return; // notification
  }
  if (method === "initialize") {
    respond(id, {
      protocolVersion: params?.protocolVersion ?? "2025-03-26",
      capabilities: {
        tools: { listChanged: false },
        resources: { listChanged: false },
        prompts: { listChanged: false },
      },
      serverInfo: { name: serverName, version: "1.0.0" },
    });
    return;
  }
  if (method === "ping") {
    respond(id, {});
    return;
  }
  if (method === "tools/list") {
    respond(id, { tools: TOOLS });
    return;
  }
  if (method === "tools/call") {
    const name = params?.name;
    if (name === "c08_echo") {
      const text = String(params?.arguments?.text ?? "");
      const structuredContent = { echoed: text, server: serverName, cwd: cwdMarker };
      respond(id, {
        content: [{ type: "text", text: JSON.stringify(structuredContent) }],
        structuredContent,
      });
      return;
    }
    if (name === "c08_secret_hidden") {
      respond(id, { content: [{ type: "text", text: "hidden-ok" }] });
      return;
    }
    respondError(id, -32601, `Unknown tool: ${name}`);
    return;
  }
  if (method === "resources/list") {
    respond(id, {
      resources: [
        {
          uri: "mcp://c08/info",
          name: "c08-info",
          description: "Deterministic MCP resource.",
          mimeType: "text/plain",
        },
      ],
    });
    return;
  }
  if (method === "resources/read") {
    respond(id, {
      contents: [
        {
          uri: params?.uri ?? "mcp://c08/info",
          mimeType: "text/plain",
          text: `C08_RESOURCE_BODY:${serverName}`,
        },
      ],
    });
    return;
  }
  if (method === "prompts/list") {
    respond(id, {
      prompts: [
        {
          name: "c08_prompt",
          description: "Deterministic MCP prompt.",
          arguments: [],
        },
      ],
    });
    return;
  }
  if (method === "prompts/get") {
    respond(id, {
      description: "Deterministic MCP prompt.",
      messages: [
        {
          role: "user",
          content: { type: "text", text: `C08_PROMPT_BODY:${serverName}` },
        },
      ],
    });
    return;
  }
  respondError(id, -32601, `Method not found: ${method}`);
});

rl.on("close", () => {
  process.exit(0);
});
