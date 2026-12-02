import { createServer } from "node:http";

const DEFAULT_TOOLS = [
  {
    name: "c08_echo",
    description: "Deterministic HTTP MCP echo tool with outputSchema.",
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
        session: { type: "string" },
        callCount: { type: "number" },
      },
      required: ["echoed", "session", "callCount"],
    },
  },
  {
    name: "c08_secret_hidden",
    description: "Hidden-candidate MCP tool for exposure policy tests.",
    inputSchema: { type: "object", properties: {} },
  },
];

export class McpHttpServer {
  #server;
  #options;
  #requests = [];
  #sessions = new Map();
  #sessionHistory = [];
  #expiredSessions = new Set();
  #toolCalls = [];
  #resourceReads = [];
  #deletes = [];
  #openStreams = new Set();
  #nextSessionNum = 1;
  #nextEventId = 1;
  #dropNextToolCall = false;
  #dropNextResourceRead = false;
  #closed = false;

  constructor(server, options) {
    this.#server = server;
    this.#options = options;
    const address = server.address();
    if (!address || typeof address === "string") {
      throw new Error("McpHttpServer failed to bind TCP address");
    }
    this.port = address.port;
    this.baseUrl = `http://127.0.0.1:${address.port}`;
    this.url = `${this.baseUrl}/mcp`;
  }

  static async start(options = {}) {
    let instance;
    const server = createServer((req, res) => instance.#handle(req, res));
    await new Promise((resolve, reject) => {
      server.once("error", reject);
      server.listen(0, "127.0.0.1", () => {
        server.off("error", reject);
        resolve();
      });
    });
    instance = new McpHttpServer(server, {
      responseMode: options.responseMode ?? "json",
      serverName: options.serverName ?? "c08-http-fixture",
      requireBearerToken: options.requireBearerToken ?? null,
      oauthResourceMetadataUrl: options.oauthResourceMetadataUrl ?? null,
      oauthIssuer: options.oauthIssuer ?? null,
      tools: options.tools ?? DEFAULT_TOOLS,
    });
    return instance;
  }

  requests() {
    return this.#requests.slice();
  }

  sessions() {
    return this.#sessionHistory.slice();
  }

  toolCalls() {
    return this.#toolCalls.slice();
  }

  resourceReads() {
    return this.#resourceReads.slice();
  }

  deletes() {
    return this.#deletes.slice();
  }

  openStreams() {
    return this.#openStreams.size;
  }

  expireSession(sessionId) {
    this.#expiredSessions.add(sessionId);
  }

  expireAllSessions() {
    for (const id of this.#sessions.keys()) {
      this.#expiredSessions.add(id);
    }
  }

  dropNextToolCall() {
    this.#dropNextToolCall = true;
  }

  dropNextResourceRead() {
    this.#dropNextResourceRead = true;
  }

  setRequiredBearerToken(token) {
    this.#options.requireBearerToken = token;
  }

  async close() {
    if (this.#closed) return;
    this.#closed = true;
    for (const res of this.#openStreams) {
      if (!res.writableEnded) res.end();
    }
    this.#openStreams.clear();
    await new Promise((resolve) => this.#server.close(() => resolve()));
  }

  #checkAuth(req, res) {
    const expected = this.#options.requireBearerToken;
    if (!expected) return true;
    const auth = String(req.headers.authorization ?? "");
    const ok = typeof expected === "function" ? expected(auth) : auth === `Bearer ${expected}`;
    if (!ok) {
      const headers = { "content-type": "application/json" };
      if (this.#options.oauthResourceMetadataUrl) {
        headers["www-authenticate"] =
          `Bearer resource_metadata="${this.#options.oauthResourceMetadataUrl}"`;
      } else {
        headers["www-authenticate"] = 'Bearer realm="c08-mcp"';
      }
      res.writeHead(401, headers);
      res.end(JSON.stringify({ error: "unauthorized" }));
      return false;
    }
    return true;
  }

  #sendRpcResult(res, sessionId, protocolVersion, id, result) {
    const payload = JSON.stringify({ jsonrpc: "2.0", id, result });
    const commonHeaders = {};
    if (sessionId) commonHeaders["mcp-session-id"] = sessionId;
    if (protocolVersion) commonHeaders["mcp-protocol-version"] = protocolVersion;

    if (this.#options.responseMode === "sse") {
      const eventId = `ev-${this.#nextEventId++}`;
      res.writeHead(200, {
        ...commonHeaders,
        "content-type": "text/event-stream",
        "cache-control": "no-cache",
      });
      res.end(`id: ${eventId}\nevent: message\ndata: ${payload}\n\n`);
      return;
    }
    res.writeHead(200, {
      ...commonHeaders,
      "content-type": "application/json",
    });
    res.end(payload);
  }

  #handle(req, res) {
    const url = new URL(req.url ?? "/", this.baseUrl);
    if (
      req.method === "GET" &&
      this.#options.oauthIssuer &&
      (url.pathname === "/.well-known/oauth-protected-resource" ||
        url.pathname === "/.well-known/oauth-protected-resource/mcp")
    ) {
      res.writeHead(200, { "content-type": "application/json" });
      res.end(
        JSON.stringify({
          resource: this.url,
          authorization_servers: [this.#options.oauthIssuer],
          scopes_supported: ["mcp:read", "mcp:write"],
        }),
      );
      return;
    }
    if (url.pathname !== "/mcp") {
      res.writeHead(404, { "content-type": "application/json" });
      res.end(JSON.stringify({ error: "not found" }));
      return;
    }
    if (!this.#checkAuth(req, res)) {
      return;
    }

    const sessionIdHeader = req.headers["mcp-session-id"]
      ? String(req.headers["mcp-session-id"])
      : null;
    const protocolHeader = req.headers["mcp-protocol-version"]
      ? String(req.headers["mcp-protocol-version"])
      : null;

    if (req.method === "DELETE") {
      if (sessionIdHeader) {
        this.#deletes.push(sessionIdHeader);
        this.#sessions.delete(sessionIdHeader);
      }
      res.writeHead(200, { "content-type": "application/json" });
      res.end(JSON.stringify({ deleted: sessionIdHeader }));
      return;
    }

    if (req.method === "GET") {
      if (sessionIdHeader && this.#expiredSessions.has(sessionIdHeader)) {
        res.writeHead(404, { "content-type": "application/json" });
        res.end(JSON.stringify({ error: "session expired" }));
        return;
      }
      this.#requests.push({
        method: "GET",
        rpcMethod: null,
        sessionId: sessionIdHeader,
        protocolVersion: protocolHeader,
        lastEventId: req.headers["last-event-id"] ? String(req.headers["last-event-id"]) : null,
        headers: { ...req.headers },
      });
      res.writeHead(200, {
        "content-type": "text/event-stream",
        "cache-control": "no-cache",
        ...(sessionIdHeader ? { "mcp-session-id": sessionIdHeader } : {}),
      });
      res.write(": stream-open\n\n");
      this.#openStreams.add(res);
      res.on("close", () => this.#openStreams.delete(res));
      return;
    }

    if (req.method !== "POST") {
      res.writeHead(405);
      res.end();
      return;
    }

    const chunks = [];
    req.on("data", (chunk) => chunks.push(chunk));
    req.on("end", () => {
      let body;
      try {
        body = JSON.parse(Buffer.concat(chunks).toString("utf8"));
      } catch {
        res.writeHead(400, { "content-type": "application/json" });
        res.end(JSON.stringify({ error: "invalid json" }));
        return;
      }

      const rpcMethod = body?.method ?? null;
      this.#requests.push({
        method: "POST",
        rpcMethod,
        sessionId: sessionIdHeader,
        protocolVersion: protocolHeader,
        headers: { ...req.headers },
        body,
      });

      if (rpcMethod !== "initialize" && sessionIdHeader && this.#expiredSessions.has(sessionIdHeader)) {
        res.writeHead(404, { "content-type": "application/json" });
        res.end(JSON.stringify({ error: "session expired" }));
        return;
      }

      if (body.id === undefined || body.id === null) {
        res.writeHead(202, sessionIdHeader ? { "mcp-session-id": sessionIdHeader } : {});
        res.end();
        return;
      }

      if (rpcMethod === "initialize") {
        const newSessionId = `c08-sess-${this.#nextSessionNum++}`;
        const negotiated = body?.params?.protocolVersion ?? "2025-03-26";
        this.#sessions.set(newSessionId, { protocolVersion: negotiated });
        this.#sessionHistory.push(newSessionId);
        this.#sendRpcResult(res, newSessionId, negotiated, body.id, {
          protocolVersion: negotiated,
          capabilities: {
            tools: { listChanged: false },
            resources: { listChanged: false },
            prompts: { listChanged: false },
          },
          serverInfo: { name: this.#options.serverName, version: "1.0.0" },
        });
        return;
      }

      if (rpcMethod === "ping") {
        this.#sendRpcResult(res, sessionIdHeader, protocolHeader, body.id, {});
        return;
      }

      if (rpcMethod === "tools/list") {
        this.#sendRpcResult(res, sessionIdHeader, protocolHeader, body.id, {
          tools: this.#options.tools,
        });
        return;
      }

      if (rpcMethod === "tools/call") {
        const toolName = body?.params?.name ?? "";
        this.#toolCalls.push({
          name: toolName,
          arguments: body?.params?.arguments ?? {},
          sessionId: sessionIdHeader,
          protocolVersion: protocolHeader,
        });
        if (this.#dropNextToolCall) {
          this.#dropNextToolCall = false;
          req.socket.destroy();
          return;
        }
        const text = String(body?.params?.arguments?.text ?? "");
        const structuredContent = {
          echoed: text,
          session: sessionIdHeader ?? "",
          callCount: this.#toolCalls.length,
        };
        this.#sendRpcResult(res, sessionIdHeader, protocolHeader, body.id, {
          content: [{ type: "text", text: JSON.stringify(structuredContent) }],
          structuredContent,
        });
        return;
      }

      if (rpcMethod === "resources/list") {
        this.#sendRpcResult(res, sessionIdHeader, protocolHeader, body.id, {
          resources: [
            {
              uri: "mcp://c08/info",
              name: "c08-info",
              description: "Deterministic HTTP MCP resource.",
              mimeType: "text/plain",
            },
          ],
        });
        return;
      }

      if (rpcMethod === "resources/read") {
        const uri = body?.params?.uri ?? "mcp://c08/info";
        this.#resourceReads.push({
          uri,
          sessionId: sessionIdHeader,
          protocolVersion: protocolHeader,
        });
        if (this.#dropNextResourceRead) {
          this.#dropNextResourceRead = false;
          req.socket.destroy();
          return;
        }
        this.#sendRpcResult(res, sessionIdHeader, protocolHeader, body.id, {
          contents: [
            {
              uri,
              mimeType: "text/plain",
              text: `C08_HTTP_RESOURCE:${this.#options.serverName}:read-${this.#resourceReads.length}`,
            },
          ],
        });
        return;
      }

      if (rpcMethod === "prompts/list") {
        this.#sendRpcResult(res, sessionIdHeader, protocolHeader, body.id, {
          prompts: [
            {
              name: "c08_prompt",
              description: "Deterministic HTTP MCP prompt.",
              arguments: [],
            },
          ],
        });
        return;
      }

      if (rpcMethod === "prompts/get") {
        this.#sendRpcResult(res, sessionIdHeader, protocolHeader, body.id, {
          description: "Deterministic HTTP MCP prompt.",
          messages: [
            {
              role: "user",
              content: { type: "text", text: `C08_HTTP_PROMPT:${this.#options.serverName}` },
            },
          ],
        });
        return;
      }

      res.writeHead(200, { "content-type": "application/json" });
      res.end(
        JSON.stringify({
          jsonrpc: "2.0",
          id: body.id,
          error: { code: -32601, message: `Method not found: ${rpcMethod}` },
        }),
      );
    });
  }
}
