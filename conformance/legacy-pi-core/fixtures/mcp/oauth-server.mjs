import { createHash } from "node:crypto";
import { createServer } from "node:http";

function base64UrlSha256(input) {
  return createHash("sha256")
    .update(input)
    .digest("base64")
    .replaceAll("+", "-")
    .replaceAll("/", "_")
    .replace(/=+$/u, "");
}

export class McpOAuthServer {
  #server;
  #resourceUrl;
  #clients = new Map();
  #codes = new Map();
  #refreshTokens = new Map();
  #activeAccessTokens = new Set();
  #authorizations = [];
  #tokenExchanges = [];
  #refreshes = [];
  #nextId = 1;
  #closed = false;

  constructor(server, resourceUrl) {
    this.#server = server;
    this.#resourceUrl = resourceUrl;
    const address = server.address();
    if (!address || typeof address === "string") {
      throw new Error("McpOAuthServer failed to bind TCP address");
    }
    this.issuer = `http://127.0.0.1:${address.port}`;
    this.resourceMetadataUrl = `${this.issuer}/.well-known/oauth-protected-resource`;
  }

  static async start({ resourceUrl = null } = {}) {
    let instance;
    const server = createServer((req, res) => instance.#handle(req, res));
    await new Promise((resolve, reject) => {
      server.once("error", reject);
      server.listen(0, "127.0.0.1", () => {
        server.off("error", reject);
        resolve();
      });
    });
    instance = new McpOAuthServer(server, resourceUrl);
    return instance;
  }

  setResourceUrl(resourceUrl) {
    this.#resourceUrl = resourceUrl;
  }

  authorizations() {
    return this.#authorizations.slice();
  }

  tokenExchanges() {
    return this.#tokenExchanges.slice();
  }

  refreshes() {
    return this.#refreshes.slice();
  }

  isValidBearer(authorizationHeader) {
    const prefix = "Bearer ";
    if (!authorizationHeader.startsWith(prefix)) return false;
    return this.#activeAccessTokens.has(authorizationHeader.slice(prefix.length));
  }

  async close() {
    if (this.#closed) return;
    this.#closed = true;
    await new Promise((resolve) => this.#server.close(() => resolve()));
  }

  #handle(req, res) {
    const url = new URL(req.url ?? "/", this.issuer);

    if (req.method === "GET" && url.pathname === "/.well-known/oauth-protected-resource") {
      res.writeHead(200, { "content-type": "application/json" });
      res.end(
        JSON.stringify({
          resource: this.#resourceUrl ?? `${this.issuer}/mcp`,
          authorization_servers: [this.issuer],
          scopes_supported: ["mcp:read", "mcp:write"],
        }),
      );
      return;
    }

    if (req.method === "GET" && url.pathname === "/.well-known/oauth-authorization-server") {
      res.writeHead(200, { "content-type": "application/json" });
      res.end(
        JSON.stringify({
          issuer: this.issuer,
          authorization_endpoint: `${this.issuer}/authorize`,
          token_endpoint: `${this.issuer}/token`,
          registration_endpoint: `${this.issuer}/register`,
          response_types_supported: ["code"],
          grant_types_supported: ["authorization_code", "refresh_token"],
          code_challenge_methods_supported: ["S256"],
          token_endpoint_auth_methods_supported: ["none"],
        }),
      );
      return;
    }

    if (req.method === "POST" && url.pathname === "/register") {
      const chunks = [];
      req.on("data", (c) => chunks.push(c));
      req.on("end", () => {
        let body = {};
        try {
          body = JSON.parse(Buffer.concat(chunks).toString("utf8"));
        } catch {
          res.writeHead(400, { "content-type": "application/json" });
          res.end(JSON.stringify({ error: "invalid_client_metadata" }));
          return;
        }
        const clientId = `c08-client-${this.#nextId++}`;
        this.#clients.set(clientId, body);
        res.writeHead(201, { "content-type": "application/json" });
        res.end(
          JSON.stringify({
            client_id: clientId,
            client_name: body.client_name ?? "c08-client",
            redirect_uris: body.redirect_uris ?? [],
            token_endpoint_auth_method: "none",
          }),
        );
      });
      return;
    }

    if (req.method === "GET" && url.pathname === "/authorize") {
      const redirectUri = url.searchParams.get("redirect_uri");
      const state = url.searchParams.get("state");
      const clientId = url.searchParams.get("client_id");
      const codeChallenge = url.searchParams.get("code_challenge");
      if (!redirectUri) {
        res.writeHead(400, { "content-type": "application/json" });
        res.end(JSON.stringify({ error: "invalid_request" }));
        return;
      }
      const code = `c08-code-${this.#nextId++}`;
      this.#codes.set(code, { clientId, redirectUri, codeChallenge });
      this.#authorizations.push({ clientId, redirectUri, state });
      const target = new URL(redirectUri);
      target.searchParams.set("code", code);
      if (state) target.searchParams.set("state", state);
      res.writeHead(302, { location: target.toString() });
      res.end();
      return;
    }

    if (req.method === "POST" && url.pathname === "/token") {
      const chunks = [];
      req.on("data", (c) => chunks.push(c));
      req.on("end", () => {
        const raw = Buffer.concat(chunks).toString("utf8");
        const params = new URLSearchParams(raw);
        const grantType = params.get("grant_type");
        if (grantType === "authorization_code") {
          const code = params.get("code");
          const record = code ? this.#codes.get(code) : null;
          if (!record) {
            res.writeHead(400, { "content-type": "application/json" });
            res.end(JSON.stringify({ error: "invalid_grant" }));
            return;
          }
          const verifier = params.get("code_verifier");
          if (record.codeChallenge && (!verifier || base64UrlSha256(verifier) !== record.codeChallenge)) {
            res.writeHead(400, { "content-type": "application/json" });
            res.end(JSON.stringify({ error: "invalid_grant", error_description: "PKCE mismatch" }));
            return;
          }
          this.#codes.delete(code);
          const accessToken = `c08-access-token-${this.#nextId++}`;
          const refreshToken = `c08-refresh-token-${this.#nextId++}`;
          this.#activeAccessTokens.add(accessToken);
          this.#refreshTokens.set(refreshToken, { clientId: record.clientId });
          this.#tokenExchanges.push({ grantType, clientId: record.clientId });
          res.writeHead(200, { "content-type": "application/json" });
          res.end(
            JSON.stringify({
              access_token: accessToken,
              token_type: "Bearer",
              expires_in: 3600,
              refresh_token: refreshToken,
            }),
          );
          return;
        }
        if (grantType === "refresh_token") {
          const refreshToken = params.get("refresh_token");
          const record = refreshToken ? this.#refreshTokens.get(refreshToken) : null;
          if (!record) {
            res.writeHead(400, { "content-type": "application/json" });
            res.end(JSON.stringify({ error: "invalid_grant" }));
            return;
          }
          this.#refreshTokens.delete(refreshToken);
          const accessToken = `c08-access-token-rotated-${this.#nextId++}`;
          const nextRefresh = `c08-refresh-token-rotated-${this.#nextId++}`;
          this.#activeAccessTokens.add(accessToken);
          this.#refreshTokens.set(nextRefresh, { clientId: record.clientId });
          this.#refreshes.push({ clientId: record.clientId });
          res.writeHead(200, { "content-type": "application/json" });
          res.end(
            JSON.stringify({
              access_token: accessToken,
              token_type: "Bearer",
              expires_in: 3600,
              refresh_token: nextRefresh,
            }),
          );
          return;
        }
        res.writeHead(400, { "content-type": "application/json" });
        res.end(JSON.stringify({ error: "unsupported_grant_type" }));
      });
      return;
    }

    res.writeHead(404, { "content-type": "application/json" });
    res.end(JSON.stringify({ error: "not found" }));
  }
}
