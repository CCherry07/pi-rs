import { createHash } from "node:crypto";
import { createServer } from "node:http";

export function hashPayload(value) {
  return createHash("sha256")
    .update(JSON.stringify(value ?? null))
    .digest("hex")
    .slice(0, 16);
}

export class ExtensionControlServer {
  #server;
  #events = [];
  #gates = new Map();
  #gateWaiters = new Map();
  #closed = false;

  constructor(server) {
    this.#server = server;
    const address = server.address();
    if (!address || typeof address === "string") {
      throw new Error("ExtensionControlServer failed to bind TCP address");
    }
    this.baseUrl = `http://127.0.0.1:${address.port}`;
  }

  static async start() {
    let instance;
    const server = createServer((req, res) => instance.#handle(req, res));
    await new Promise((resolve, reject) => {
      server.once("error", reject);
      server.listen(0, "127.0.0.1", () => {
        server.off("error", reject);
        resolve();
      });
    });
    instance = new ExtensionControlServer(server);
    return instance;
  }

  get events() {
    return this.#events.slice();
  }

  awaitGateWaiter(name, timeoutMs = 15_000) {
    const existing = this.#gates.get(name);
    if (existing && existing.responders.length > 0) {
      return Promise.resolve();
    }
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        reject(new Error(`Timed out waiting for extension gate "${name}"`));
      }, timeoutMs);
      timer.unref?.();
      const waiters = this.#gateWaiters.get(name) ?? [];
      waiters.push(() => {
        clearTimeout(timer);
        resolve();
      });
      this.#gateWaiters.set(name, waiters);
    });
  }

  releaseGate(name, payload = { released: true }) {
    const gate = this.#gates.get(name) ?? { released: false, payload: null, responders: [] };
    gate.released = true;
    gate.payload = payload;
    this.#gates.set(name, gate);
    const body = JSON.stringify(payload);
    while (gate.responders.length > 0) {
      const res = gate.responders.shift();
      if (!res.writableEnded) {
        res.writeHead(200, { "content-type": "application/json" });
        res.end(body);
      }
    }
  }

  async close() {
    if (this.#closed) return;
    this.#closed = true;
    for (const [name, gate] of this.#gates.entries()) {
      for (const res of gate.responders) {
        if (!res.writableEnded) {
          res.writeHead(410, { "content-type": "application/json" });
          res.end(JSON.stringify({ closed: true, gate: name }));
        }
      }
      gate.responders.length = 0;
    }
    await new Promise((resolve) => this.#server.close(() => resolve()));
  }

  #handle(req, res) {
    const url = new URL(req.url ?? "/", this.baseUrl);
    if (req.method === "POST" && url.pathname === "/event") {
      const chunks = [];
      req.on("data", (chunk) => chunks.push(chunk));
      req.on("end", () => {
        try {
          const parsed = JSON.parse(Buffer.concat(chunks).toString("utf8"));
          this.#events.push(parsed);
          res.writeHead(200, { "content-type": "application/json" });
          res.end(JSON.stringify({ ok: true }));
        } catch (error) {
          res.writeHead(400, { "content-type": "application/json" });
          res.end(JSON.stringify({ error: String(error) }));
        }
      });
      return;
    }

    if (req.method === "GET" && url.pathname.startsWith("/gate/")) {
      const name = decodeURIComponent(url.pathname.slice("/gate/".length));
      const gate = this.#gates.get(name) ?? { released: false, payload: null, responders: [] };
      this.#gates.set(name, gate);
      if (gate.released) {
        res.writeHead(200, { "content-type": "application/json" });
        res.end(JSON.stringify(gate.payload));
        return;
      }
      gate.responders.push(res);
      const waiters = this.#gateWaiters.get(name);
      if (waiters) {
        this.#gateWaiters.delete(name);
        for (const notify of waiters) notify();
      }
      return;
    }

    res.writeHead(404, { "content-type": "application/json" });
    res.end(JSON.stringify({ error: "not found" }));
  }
}
